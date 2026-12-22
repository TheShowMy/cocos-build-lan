use super::*;
use std::time::Duration;

// Version lines only preserve existing URLs and migrated freeze flags. New
// previews are uniquely identified by the project and upstream branch.
fn numeric_version(value: &str) -> Option<[u32; 3]> {
    let mut parts = value.trim_start_matches('v').split(['.', '_', '-']);
    Some([
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ])
}

fn game_version(doc: &Document, request: &AddBranch, default: &str) -> String {
    let known = || doc.catalog.for_project(&request.project_id);
    let [major, minor, patch] = request
        .branch
        .rsplit('/')
        .find_map(numeric_version)
        .or_else(|| {
            known()
                .find(|e| e.branch == "master")
                .and_then(|e| numeric_version(&e.version))
        })
        .or_else(|| {
            known()
                .filter_map(|e| {
                    let scope = doc.catalog.scope(e)?;
                    let p = doc.published.iter().find(|p| p.scope == scope)?;
                    numeric_version(&p.version)
                })
                .max()
        })
        .or_else(|| numeric_version(default))
        .unwrap_or([1, 0, 0]);
    format!("{major}.{minor}.{patch}")
}

fn path_name(branch: &str) -> String {
    if branch == "master" {
        return branch.into();
    }
    let prefix: String = branch
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                c
            } else {
                '-'
            }
        })
        .take(60)
        .collect();
    let prefix = prefix.trim_matches(['.', '-', '_']);
    format!(
        "{}-{}",
        if prefix.is_empty() { "branch" } else { prefix },
        export::repo_key(branch)
    )
}

pub(super) fn check_edit(old: &Catalog, next: &Catalog) -> Result<(), AppError> {
    // A legacy whole-catalog PUT must not orphan objects, switch an existing
    // URL to another branch, or choose a prefix to be deleted later.
    if old.environments.len() != next.environments.len()
        || old.environments.iter().any(|e| {
            next.environments
                .iter()
                .find(|n| n.id == e.id)
                .is_none_or(|n| {
                    n.branch != e.branch
                        || n.version != e.version
                        || n.name != e.name
                        || n.version_line_id != e.version_line_id
                        || old.scope(e) != next.scope(n)
                })
        })
        || next.lines.iter().any(|l| !old.lines.contains(l))
        || old.lines.iter().any(|l| {
            !next.lines.contains(l) && next.projects.iter().any(|p| p.project_id == l.project_id)
        })
    {
        return Err(AppError::conflict(
            "预览分支由服务管理，请刷新页面后使用添加或删除操作",
        ));
    }
    Ok(())
}

impl Document {
    fn check_add(&self, req: &AddBranch) -> Result<(), AppError> {
        if self.catalog.revision != req.revision {
            return Err(AppError::conflict("预览配置已变更，请刷新后再试"));
        }
        if !self
            .catalog
            .projects
            .iter()
            .any(|p| p.project_id == req.project_id)
        {
            return Err(AppError::not_found("预览项目不存在"));
        }
        check_branch(&req.branch)?;
        check_branch(&req.config_branch)?;
        if self
            .catalog
            .for_project(&req.project_id)
            .any(|e| e.branch == req.branch)
        {
            return Err(AppError::conflict("该项目已添加此预览分支"));
        }
        Ok(())
    }

    fn add(&mut self, settings: &AppSettings, req: AddBranch) -> Result<Execution, AppError> {
        self.check_add(&req)?;
        let project = settings
            .projects
            .iter()
            .find(|p| p.id == req.project_id)
            .ok_or_else(|| AppError::not_found("项目不存在"))?;
        let version = game_version(self, &req, &project.version);
        let mut catalog = self.catalog.clone();
        let line_id = if let Some(line) = catalog
            .lines
            .iter()
            .find(|l| l.project_id == req.project_id && l.name == version)
        {
            if line.frozen {
                return Err(AppError::conflict("该版本的旧预览已冻结"));
            }
            line.id.clone()
        } else {
            let id = Uuid::new_v4().to_string();
            catalog.lines.push(VersionLine {
                id: id.clone(),
                project_id: req.project_id,
                name: version.clone(),
                base_version: version.clone(),
                frozen: false,
            });
            id
        };
        let id = Uuid::new_v4().to_string();
        catalog.environments.push(Environment {
            id: id.clone(),
            version_line_id: line_id,
            name: path_name(&req.branch),
            branch: req.branch,
            config_name: req.config_name,
            config_branch: req.config_branch,
            version,
            remark: String::new(),
        });
        validate_catalog(&mut catalog, &self.catalog, settings)?;
        catalog.revision += 1;
        self.catalog = catalog;
        self.enqueue(settings, &id, Kind::Build, false)
    }

    fn begin_delete(
        &mut self,
        id: &str,
        revision: u64,
    ) -> Result<(String, Option<Uuid>), AppError> {
        if self.catalog.revision != revision {
            return Err(AppError::conflict("预览配置已变更，请刷新后再试"));
        }
        let env = self
            .catalog
            .environments
            .iter()
            .find(|e| e.id == id)
            .ok_or_else(|| AppError::not_found("预览分支不存在"))?;
        let scope = self
            .catalog
            .scope(env)
            .filter(|s| preview_store::valid_scope(s))
            .ok_or_else(|| AppError::validation("预览路径无效"))?;
        if self
            .tasks
            .iter()
            .any(|t| (t.env_id == id || t.scope == scope) && t.status.active())
        {
            return Err(AppError::conflict(
                "该分支仍有排队或执行中的任务，请先等待完成或取消",
            ));
        }
        if self
            .catalog
            .environments
            .iter()
            .any(|e| e.id != id && self.catalog.scope(e).as_ref() == Some(&scope))
        {
            return Err(AppError::conflict("预览路径仍被其他分支引用"));
        }
        let expected = self
            .published
            .iter()
            .find(|p| p.scope == scope)
            .map(|p| Uuid::parse_str(&p.execution))
            .transpose()
            .map_err(|_| AppError::validation("预览发布记录无效"))?;
        if !self.deleting.iter().any(|item| item == id) {
            self.deleting.push(id.to_owned());
            self.catalog.revision += 1;
        }
        Ok((scope, expected))
    }

    fn finish_delete(&mut self, id: &str, scope: &str) {
        let project_id = self
            .catalog
            .environments
            .iter()
            .find(|e| e.id == id)
            .and_then(|e| self.catalog.parents(e))
            .map(|(p, _)| p.project_id.clone());
        self.catalog.environments.retain(|e| e.id != id);
        self.catalog.lines.retain(|l| {
            Some(&l.project_id) != project_id.as_ref()
                || self
                    .catalog
                    .environments
                    .iter()
                    .any(|e| e.version_line_id == l.id)
        });
        self.deleting.retain(|item| item != id);
        self.published.retain(|p| p.scope != scope);
        self.resource_seeds.remove(scope);
        self.catalog.revision += 1;
    }
}

pub async fn add_branch(state: &AppState, req: AddBranch) -> Result<Dashboard, AppError> {
    data(state).await?.check_add(&req)?;
    if !store_path(state).is_file() {
        return Err(AppError::validation("请先配置预览对象存储"));
    }
    let groups = channels(state, &req.project_id, &req.branch).await?;
    if !groups
        .iter()
        .any(|g| g.name == req.config_name && g.branches.contains(&req.config_branch))
    {
        return Err(AppError::validation("配置分支已失效，请重新选择渠道和分支"));
    }
    let _edit = state.settings_edit.lock().await;
    let settings = state.get_settings().await;
    change(state, |d| {
        if state.shutting_down.load(Ordering::SeqCst) {
            return Err(AppError::conflict("构建机正在退出"));
        }
        d.add(&settings, req)
    })
    .await?;
    state.preview.wakeup.notify_one();
    dashboard(state).await
}

pub async fn delete_branch(state: &AppState, id: &str, revision: u64) -> Result<(), AppError> {
    // Keep the durable marker until both storage and local cleanup succeed.
    // Never hold the document lock over network or filesystem operations.
    let _lock = state
        .preview
        .maintenance
        .try_lock()
        .map_err(|_| AppError::conflict("正在清理预览文件，请稍后重试"))?;
    let storage = store(state).await?;
    let (scope, expected) = change(state, |d| d.begin_delete(id, revision)).await?;
    pipeline::remove_branch_runs(state, id).await?;
    storage.purge(&scope, expected).await?;
    sync_directory(state).await?;
    change(state, |d| {
        d.finish_delete(id, &scope);
        Ok(())
    })
    .await
}

pub(super) async fn sync_directory(state: &AppState) -> Result<(), AppError> {
    let mut last = state.preview.directory.lock().await;
    let settings = state.get_settings().await;
    let entries = {
        let doc = data(state).await?;
        let mut entries = Vec::new();
        for project in &doc.catalog.projects {
            let name = settings
                .projects
                .iter()
                .find(|p| p.id == project.project_id)
                .map_or(&project.slug, |p| &p.name);
            for e in doc.catalog.for_project(&project.project_id) {
                if !doc.deleting.contains(&e.id) {
                    entries.push(DirectoryEntry {
                        project: name.clone(),
                        scope: doc.catalog.scope(e).unwrap(),
                        branch: e.branch.clone(),
                    });
                }
            }
        }
        entries
    };
    if last.as_ref() != Some(&entries) {
        let storage = store(state).await?;
        tokio::time::timeout(Duration::from_secs(10), storage.sync_directory(&entries))
            .await
            .map_err(|_| AppError::internal("同步预览目录超时"))??;
        *last = Some(entries);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::worker::tests::fixture;
    use super::*;
    use std::fs;

    fn request(branch: &str) -> AddBranch {
        AddBranch {
            project_id: "p".into(),
            branch: branch.into(),
            config_name: "dev".into(),
            config_branch: "master".into(),
            revision: 0,
        }
    }

    #[test]
    fn branch_names_are_stable_safe_and_distinct() {
        let mut names = HashSet::new();
        for branch in [
            "master",
            "Master",
            "测试/一",
            "测试/二",
            "feature/a",
            "feature-a",
            "a.b#%+<x>",
            &"分支".repeat(200),
        ] {
            let name = path_name(branch);
            assert!(valid_name(&name) && name.is_ascii());
            assert!(names.insert(name.to_lowercase()));
            assert_eq!(name, path_name(branch));
        }
        assert_eq!(path_name("master"), "master");
        for branch in ["../tmp", "a/../../master", "a//b", "a.lock", "-master"] {
            assert!(check_branch(branch).is_err());
        }
    }

    #[tokio::test]
    async fn add_is_unique_per_project_and_queues_an_immutable_snapshot() {
        let (_temp, state) = fixture().await;
        let settings = state.get_settings().await;
        let mut d = data(&state).await.unwrap().clone();
        assert!(d.add(&settings, request("master")).is_err());
        let task = d.add(&settings, request("release/6.8.2.0_dev")).unwrap();
        assert_eq!(task.kind, Kind::Build);
        assert_eq!(task.status, Status::Pending);
        assert!(task.scope.starts_with("red/6.8.2/"));
        assert_eq!(d.inputs[&task.id].env.version, "6.8.2");
        assert!(d.add(&settings, request("other")).is_err());
        let mut same = request("release/6.8.2.0_dev");
        same.revision = d.catalog.revision;
        same.config_branch = "develop".into();
        assert!(d.add(&settings, same).is_err());
        assert_eq!(d.tasks.len(), 1);
        d.finish(&task.id, Status::Success, None).unwrap();
        d.published.push(Published {
            scope: task.scope.clone(),
            version: "6.9.0".into(),
            ..Default::default()
        });
        d.catalog.environments[0].branch = "develop".into();
        assert_eq!(game_version(&d, &request("master"), "6.8.0.0"), "6.9.0");
        d.published.clear();
        assert_eq!(game_version(&d, &request("master"), "6.8.0.0"), "6.8.0");
    }

    #[tokio::test]
    async fn catalog_put_cannot_drop_move_or_replace_a_preview() {
        let (_temp, state) = fixture().await;
        let old = dashboard(&state).await.unwrap().catalog;
        let mut next = old.clone();
        next.environments.clear();
        assert!(configure(&state, next).await.is_err());
        let mut next = old.clone();
        next.environments[0].branch = "feature".into();
        assert!(configure(&state, next).await.is_err());
        let mut next = old.clone();
        next.projects[0].slug = "other".into();
        assert!(configure(&state, next).await.is_err());
        let mut next = old.clone();
        next.lines[0].name = "other".into();
        assert!(configure(&state, next).await.is_err());
        let mut next = old.clone();
        next.environments[0].name = "other".into();
        assert!(configure(&state, next).await.is_err());
        assert_eq!(dashboard(&state).await.unwrap().catalog, old);
        let mut schedule = old;
        schedule.time = "02:02".into();
        configure(&state, schedule).await.unwrap();
    }

    #[tokio::test]
    async fn failed_delete_survives_restart_and_keeps_history_and_other_runs() {
        let (temp, state) = fixture().await;
        let task = enqueue(&state, "e", Kind::Build).await.unwrap();
        assert!(change(&state, |d| d.begin_delete("e", 0)).await.is_err());
        change(&state, |d| {
            d.task(&task.id)?.status = Status::Running;
            d.task(&task.id)?.phase = VERIFYING.into();
            Ok(())
        })
        .await
        .unwrap();
        assert!(change(&state, |d| d.begin_delete("e", 0)).await.is_err());
        change(&state, |d| d.finish(&task.id, Status::Failed, None))
            .await
            .unwrap();
        let runs = state.workspaces_dir().join("preview/runs");
        let ours = runs.join(task.id.replace('-', ""));
        let other = runs.join(Uuid::new_v4().simple().to_string());
        fs::create_dir_all(&other).unwrap();
        fs::create_dir_all(ours.join("project/.git")).unwrap();
        fs::write(ours.join(".owner"), &task.id).unwrap();
        let lock = ours.join("project/.git/index.lock");
        fs::write(&lock, b"busy").unwrap();
        fs::write(store_path(&state), br#"{"accessKey":"unused","secretKey":"unused","bucket":"unused","endpoint":"http://127.0.0.1:1"}"#).unwrap();
        pipeline::append(&state, &task.id, "history").await.unwrap();
        assert!(delete_branch(&state, "e", 0).await.is_err());
        assert!(lock.exists());
        let state = AppState::load(temp.path().to_path_buf()).await;
        assert_eq!(dashboard(&state).await.unwrap().deleting, ["e"]);
        assert!(enqueue(&state, "e", Kind::Build).await.is_err());
        fs::remove_file(&lock).unwrap();
        assert!(delete_branch(&state, "e", 1).await.is_err());
        assert!(!ours.exists());
        assert!(other.exists());
        let mut d = data(&state).await.unwrap();
        assert!(d.begin_delete("e", 0).is_err());
        let (scope, _) = d.begin_delete("e", 1).unwrap();
        d.finish_delete("e", &scope);
        assert!(d.catalog.environments.is_empty());
        assert!(d.deleting.is_empty());
        assert_eq!(d.tasks[0].status, Status::Failed);
        assert!(log_path(&state, &task.id).unwrap().exists());
    }
}
