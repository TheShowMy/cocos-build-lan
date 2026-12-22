//! Public preview configuration. Machine settings, paths and credentials never
//! belong to this schema. The project ID points at the existing upstream project.
use serde::{Deserialize, Serialize};

pub const PUBLIC_BASE: &str = "http://192.168.2.15:43148";

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreviewProject {
    pub project_id: String,
    pub slug: String,
    pub origin: String,
    pub infra_branch: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VersionLine {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub base_version: String,
    pub frozen: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Environment {
    pub id: String,
    pub version_line_id: String,
    pub name: String,
    pub branch: String,
    pub config_name: String,
    pub config_branch: String,
    pub version: String,
    #[serde(default)]
    pub remark: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AddBranch {
    pub revision: u64,
    pub project_id: String,
    pub branch: String,
    pub config_name: String,
    pub config_branch: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Catalog {
    pub revision: u64,
    pub projects: Vec<PreviewProject>,
    pub lines: Vec<VersionLine>,
    pub environments: Vec<Environment>,
    pub enabled: bool,
    pub time: String,
    pub bot_ids: Vec<String>,
}
impl Catalog {
    pub fn for_project<'a>(&'a self, id: &'a str) -> impl Iterator<Item = &'a Environment> {
        self.environments
            .iter()
            .filter(move |e| self.parents(e).is_some_and(|(p, _)| p.project_id == id))
    }
    pub fn parents(&self, env: &Environment) -> Option<(&PreviewProject, &VersionLine)> {
        let line = self.lines.iter().find(|l| l.id == env.version_line_id)?;
        let project = self
            .projects
            .iter()
            .find(|p| p.project_id == line.project_id)?;
        Some((project, line))
    }
    pub fn scope(&self, env: &Environment) -> Option<String> {
        let (p, l) = self.parents(env)?;
        Some(format!("{}/{}/{}", p.slug, l.name, env.name))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Channel {
    pub name: String,
    pub branches: Vec<String>,
    pub error: Option<String>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Build,
    ConfigPull,
    ConfigUpdate,
}
impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Build => "完整构建",
            Self::ConfigPull => "拉取配置",
            Self::ConfigUpdate => "更新配置",
        }
    }
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Running,
    Success,
    Failed,
    Canceled,
    Skipped,
}
impl Status {
    pub fn active(self) -> bool {
        matches!(self, Self::Pending | Self::Running)
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "等待",
            Self::Running => "执行中",
            Self::Success => "成功",
            Self::Failed => "失败",
            Self::Canceled => "已取消",
            Self::Skipped => "已跳过",
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Execution {
    pub id: String,
    pub env_id: String,
    pub scope: String,
    pub kind: Kind,
    pub scheduled: bool,
    pub created_at: String,
    pub finished_at: Option<String>,
    pub status: Status,
    pub phase: String,
    pub progress: u8,
    pub branch: String,
    pub config_name: String,
    pub config_branch: String,
    pub upstream: String,
    pub infra: String,
    pub merged: String,
    pub config: String,
    pub target: String,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Published {
    pub scope: String,
    pub resource: u32,
    pub version: String,
    pub execution: String,
    pub game: String,
    pub upstream: String,
    pub infra: String,
    pub config: String,
    pub identity: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Dashboard {
    pub catalog: Catalog,
    pub tasks: Vec<Execution>,
    pub published: Vec<Published>,
    #[serde(default)]
    pub deleting: Vec<String>,
    pub last_schedule: Option<String>,
    pub store_configured: bool,
}
