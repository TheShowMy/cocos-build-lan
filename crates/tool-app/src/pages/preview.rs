use super::settings::ModalFrame;
use crate::{AppContext, ConfirmDialog, api, models::PublicSettings};
use cocos_build_lan_contract::preview::*;
use dioxus::prelude::*;
use dioxus_free_icons::{
    Icon,
    icons::ld_icons::{
        LdChevronRight, LdClock, LdExternalLink, LdPlus, LdRefreshCw, LdSettings2, LdX,
    },
};
use dioxus_router::Link;
use gloo_timers::future::TimeoutFuture;
use serde_json::json;

#[derive(Clone, PartialEq)]
enum Editor {
    Project(PreviewProject),
    Line(VersionLine),
    Env(Environment),
    Schedule,
    Remove(String, Catalog),
    Log(String),
}
#[derive(Clone, Copy)]
struct Page {
    doc: Signal<Dashboard>,
    settings: Signal<PublicSettings>,
    editor: Signal<Option<Editor>>,
    busy: Signal<bool>,
    selected: Signal<String>,
    refresh: Signal<u32>,
    context: AppContext,
}
impl Page {
    fn open(mut self, editor: Editor) {
        self.editor.set(Some(editor))
    }
    fn close(mut self) {
        self.editor.set(None)
    }
    fn save(mut self, c: Catalog) {
        if (self.busy)() {
            return;
        }
        self.busy.set(true);
        spawn(async move {
            match api::put::<Dashboard, _>("/api/preview", &c).await {
                Ok(doc) => {
                    self.doc.set(doc);
                    self.close();
                    self.context.success("预览配置已保存");
                }
                Err(e) => self.context.error(e),
            }
            self.busy.set(false);
        });
    }
    fn run(mut self, id: String, kind: Kind) {
        if (self.busy)() {
            return;
        }
        self.busy.set(true);
        spawn(async move {
            match api::post::<Execution, _>("/api/preview/runs", &json!({"envId":id,"kind":kind}))
                .await
            {
                Ok(task) => {
                    self.context
                        .success(format!("{}已加入队列 · {}", kind.label(), &task.id[..8]));
                    self.refresh += 1;
                }
                Err(e) => self.context.error(e),
            }
            self.busy.set(false);
        });
    }
    fn cancel(mut self, id: String) {
        spawn(async move {
            match api::post_empty(&format!("/api/preview/runs/{id}/cancel"), &()).await {
                Ok(()) => {
                    self.context.success("已请求取消本次执行");
                    self.refresh += 1;
                }
                Err(e) => self.context.error(e),
            }
        });
    }
    fn project_name(self, id: &str) -> String {
        self.settings
            .read()
            .projects
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| id.to_owned())
    }
}

#[component]
pub fn Preview() -> Element {
    let mut page = Page {
        doc: use_signal(Dashboard::default),
        settings: use_signal(PublicSettings::default),
        editor: use_signal(|| None),
        busy: use_signal(|| false),
        selected: use_signal(String::new),
        refresh: use_signal(|| 0),
        context: use_context(),
    };
    use_context_provider(|| page);
    let mut error = use_signal(String::new);
    let mut ready = use_signal(|| false);
    use_effect(move || {
        let _ = (page.refresh)();
        spawn(async move {
            match api::get::<PublicSettings>("/api/settings").await {
                Ok(s) => page.settings.set(s),
                Err(e) => {
                    error.set(e);
                    return;
                }
            }
            match api::get::<Dashboard>("/api/preview").await {
                Ok(doc) => {
                    page.doc.set(doc);
                    error.set(String::new());
                    ready.set(true)
                }
                Err(e) => error.set(e),
            }
        });
    });
    use_future(move || async move {
        loop {
            let active = page.doc.peek().tasks.iter().any(|t| t.status.active());
            TimeoutFuture::new(if active { 1500 } else { 7000 }).await;
            match api::get::<Dashboard>("/api/preview").await {
                Ok(doc) => {
                    if doc.catalog.revision >= page.doc.peek().catalog.revision
                        && doc != *page.doc.peek()
                    {
                        page.doc.set(doc)
                    }
                    if !error.peek().is_empty() && *ready.peek() {
                        error.set(String::new())
                    }
                }
                Err(e) => error.set(e),
            }
        }
    });
    let doc = (page.doc)();
    let c = &doc.catalog;
    let project = c
        .projects
        .iter()
        .find(|p| p.project_id == (page.selected)())
        .or(c.projects.first())
        .cloned();
    let waiting = doc
        .tasks
        .iter()
        .filter(|t| t.status == Status::Pending)
        .count();
    let running = doc.tasks.iter().find(|t| t.status == Status::Running);
    let available = page
        .settings
        .read()
        .projects
        .iter()
        .any(|p| !c.projects.iter().any(|x| x.project_id == p.id));
    let new_project = move |_| {
        page.open(Editor::Project(PreviewProject {
            infra_branch: "test-infra".into(),
            ..Default::default()
        }))
    };
    rsx! {
        div { class:"page preview-layout",
            aside { class:"page__side preview-side",
                div {class:"section-heading",strong{"预览项目"} span {class:"spacer"}
                    button {class:"btn btn--sm btn--icon",title:"添加预览项目",disabled:!available,onclick:new_project, Icon {width:14,height:14,icon:LdPlus}}
                }
                for p in c.projects.clone(){
                    button {key:"{p.project_id}",class:if project.as_ref()==Some(&p){"preview-project selected"}else{"preview-project"},
                        onclick:move |_|page.selected.set(p.project_id.clone()),
                        span {strong{{page.project_name(&p.project_id)}} small{"/{p.slug}/"}}
                        Icon {width:14,height:14,icon:LdChevronRight}
                    }
                }
                if c.projects.is_empty(){p{class:"section-copy","尚未添加项目"}}
                div {class:"preview-schedule",
                    button {class:"btn",onclick:move |_|page.open(Editor::Schedule),Icon {width:14,height:14,icon:LdClock}
                        if c.enabled{"每天 {c.time} 检查"}else{"每日检查 · 已关闭"}
                    }
                    if let Some(when)=doc.last_schedule {p{class:"section-copy","上次检查 {when}"}}
                    small{"{PUBLIC_BASE}"}
                }
            }
            main {class:"page__main page__main--wide",
                div {class:"toolbar",
                    div {h1{"游戏预览"} p{class:"toolbar__subtitle",
                        if let Some(t)=running{"{t.scope} · {t.phase} {t.progress}% · {waiting} 项等待"}
                        else if waiting>0{"{waiting} 项等待构建机空闲"}else{"预览队列空闲"}
                    }}
                    span {class:"spacer"}
                    button {class:"btn btn--icon",title:"刷新预览",onclick:move |_|page.refresh+=1,Icon{width:15,height:15,icon:LdRefreshCw}}
                    if let Some(p)=project.clone(){
                        button {class:"btn",onclick:{let p=p.clone();move |_|page.open(Editor::Project(p.clone()))},Icon{width:15,height:15,icon:LdSettings2}"项目设置"}
                        button {class:"btn btn--primary",onclick:move |_|page.open(Editor::Line(VersionLine{project_id:p.project_id.clone(),base_version:"1.0.0".into(),..Default::default()})),Icon{width:14,height:14,icon:LdPlus}"添加版本线"}
                    }
                }
                if !error().is_empty(){div {class:"error-state","{error}"}}
                if !ready(){div {class:"empty-inline","正在加载预览配置…"}}
                else if let Some(p)=project{
                    if !doc.store_configured{
                        div {class:"preview-warning","构建机尚未配置对象存储，当前可拉取配置。"}
                    }
                    if !c.lines.iter().any(|l|l.project_id==p.project_id){
                        div {class:"empty-state","为「{page.project_name(&p.project_id)}」添加第一条版本线。"}
                    }
                    for line in c.lines.iter().filter(|l|l.project_id==p.project_id).cloned(){
                        LinePanel { key:"{line.id}", line }
                    }
                }else{
                    section {class:"settings-section preview-intro",
                        strong{"从已配置的项目开始"}
                        if available{
                            p {class:"section-copy","选择项目，填写预览仓库地址，再添加版本线和环境。"}
                            button {class:"btn btn--primary",onclick:new_project,Icon{width:14,height:14,icon:LdPlus}"添加预览项目"}
                        }else{
                            p {class:"section-copy","先在设置中添加 Cocos 引擎和项目仓库。"}
                            Link {class:"btn btn--primary",to:crate::Route::Settings{},"打开设置"}
                        }
                    }
                }
                if !doc.tasks.is_empty(){RunList{}}
            }
        }
        match (page.editor)(){
            Some(Editor::Project(value))=>rsx!{ProjectEditor{value}},
            Some(Editor::Line(value))=>rsx!{LineEditor{value}},
            Some(Editor::Env(value))=>rsx!{EnvironmentEditor{value}},
            Some(Editor::Schedule)=>rsx!{ScheduleEditor{}},
            Some(Editor::Log(id))=>rsx!{RunLog{id}},
            Some(Editor::Remove(name,next))=>rsx!{ConfirmDialog{title:"移除预览配置".to_owned(),message:format!("移除「{name}」的配置？已发布的静态文件会保留。"),confirm_label:"移除".to_owned(),danger:true,on_cancel:move |_|page.close(),on_confirm:move |_|page.save(next.clone())}},
            None=>rsx!{}
        }
    }
}

#[component]
fn LinePanel(line: VersionLine) -> Element {
    let page = use_context::<Page>();
    let doc = (page.doc)();
    let envs = doc
        .catalog
        .environments
        .iter()
        .filter(|e| e.version_line_id == line.id)
        .cloned()
        .collect::<Vec<_>>();
    rsx! {
        section {class:"settings-section preview-line",
            div {class:"section-heading",strong {class:"mono","{line.name}"}
                if line.frozen{span{class:"tag tag--warn","已冻结"}}
                span {class:"section-copy","{envs.len()} 个环境"}
                span {class:"spacer"}
                button {class:"btn btn--sm",disabled:(page.busy)(),onclick:{let id=line.id.clone();move |_|{
                    let mut c=(page.doc)().catalog;
                    if let Some(found)=c.lines.iter_mut().find(|x|x.id==id){found.frozen = !found.frozen; page.save(c)}
                }},if line.frozen{"解冻"}else{"冻结"}}
                button {class:"btn btn--sm",disabled:line.frozen,onclick:{let line=line.clone();move |_|page.open(Editor::Line(line.clone()))},"编辑版本线"}
                button {class:"btn btn--sm",disabled:line.frozen,onclick:move |_|page.open(Editor::Env(Environment{version_line_id:line.id.clone(),version:line.base_version.clone(),..Default::default()})),Icon{width:13,height:13,icon:LdPlus}"添加环境"}
            }
            if envs.is_empty(){div {class:"empty-inline","此版本线还没有环境"}}
            for env in envs{EnvRow {key:"{env.id}",env,frozen:line.frozen}}
        }
    }
}

#[component]
fn EnvRow(env: Environment, frozen: bool) -> Element {
    let page = use_context::<Page>();
    let doc = (page.doc)();
    let scope = doc.catalog.scope(&env).unwrap_or_default();
    let published = doc.published.iter().find(|x| x.scope == scope);
    let url = format!("{PUBLIC_BASE}/{scope}");
    let busy = frozen || (page.busy)();
    rsx! {
        div {class:"preview-env",
            div {class:"preview-heading",strong{"{env.name}"}span{class:"tag tag--mono","v{env.version}"}
                if let Some(p)=published {
                    span{class:"tag tag--ok",title:"已发布游戏 v{p.version}","资源 {p.resource}"}
                }else{span{class:"tag","未发布"}}
                if !env.remark.is_empty(){small{"{env.remark}"}}
                span {class:"spacer"}
                button{class:"btn btn--sm btn--ghost",disabled:frozen,onclick:{let val=env.clone();move |_|page.open(Editor::Env(val.clone()))},"编辑"}
            }
            div {class:"preview-details",
                div {small{"项目分支"}span{class:"mono","{env.branch}"}}
                div {small{"配置分支"}span{class:"mono","{env.config_name} / {env.config_branch}"}}
                div {class:"preview-links",
                    if published.is_some(){
                        for (key,title) in [("entry","游戏"),("view","调试"),("db","配置")] {
                            a {href:"{url}/{key}/",target:"_blank",rel:"noopener noreferrer","{title}" Icon{width:12,height:12,icon:LdExternalLink}}
                        }
                    }else{span {class:"mono","/{scope}/"}}
                }
                div {class:"preview-actions",
                    for kind in [Kind::ConfigPull,Kind::ConfigUpdate,Kind::Build]{
                        button {class:if kind==Kind::Build{"btn btn--primary"}else{"btn"},
                            disabled:busy||(kind!=Kind::ConfigPull&&!doc.store_configured)||(kind==Kind::ConfigUpdate&&published.is_none()),
                            onclick:{let id=env.id.clone();move |_|page.run(id.clone(),kind)},{kind.label()}}
                    }
                }
            }
        }
    }
}

#[component]
fn RunList() -> Element {
    let page = use_context::<Page>();
    let mut count = use_signal(|| 12usize);
    let doc = (page.doc)();
    rsx! {
        section {class:"settings-section",
            div {class:"section-heading",strong{"执行记录"}small{class:"section-copy","所有预览项目"}}
            div {class:"table-panel table-panel--flush preview-runs",
                table{class:"table",
                    thead{tr{th{"执行 ID"}th{"环境"}th{"操作"}th{"进度"}th{"提交时间"}th{"操作"}}}
                    tbody{for t in doc.tasks.iter().take(count()).cloned(){
                        tr {key:"{t.id}",
                            td {class:"mono",title:t.id.clone(),"{t.id.chars().take(8).collect::<String>()}"}
                            td {span{class:"mono","{t.scope}"}small{"{t.branch} · {t.config_name}/{t.config_branch}"}}
                            td {{t.kind.label()}if t.scheduled{small{"每日检查"}}}
                            td {class:"preview-phase",title:t.error.clone().unwrap_or_default(),
                                span{class:match t.status{Status::Success=>"tag tag--ok",Status::Running=>"tag tag--run",Status::Failed=>"tag tag--err",_=>"tag"},{t.status.label()}}
                                if t.status==Status::Running{small{"{t.phase} · {t.progress}%"}}
                                if let Some(ref err)=t.error{small{"{err}"}}
                            }
                            td {class:"mono",{t.created_at.replace('T'," ").chars().take(19).collect::<String>()}}
                            td {div {class:"table__actions",
                                button {class:"btn btn--sm",onclick:{let id=t.id.clone();move |_|page.open(Editor::Log(id.clone()))},"日志"}
                                if t.status.active(){button{class:"btn btn--sm btn--danger",onclick:{let id=t.id.clone();move |_|page.cancel(id.clone())},"取消"}}
                            }}
                        }
                    }}
                }
            }
            if doc.tasks.len()>count(){button{class:"btn btn--ghost",onclick:move |_|count+=20,"查看更多"}}
        }
    }
}

#[component]
fn RunLog(id: String) -> Element {
    let page = use_context::<Page>();
    let mut text = use_signal(String::new);
    let task = page.doc.read().tasks.iter().find(|t| t.id == id).cloned();
    let request = use_signal(|| id.clone());
    use_future(move || async move {
        let request = request();
        loop {
            let active = page
                .doc
                .peek()
                .tasks
                .iter()
                .any(|t| t.id == request && t.status.active());
            text.set(
                api::get_text(&format!("/api/preview/runs/{request}/log"))
                    .await
                    .unwrap_or_else(|_| "暂无日志".into()),
            );
            if !active {
                break;
            }
            TimeoutFuture::new(1800).await;
        }
    });
    rsx! {
        div {class:"overlay is-open",onclick:move |_|page.close()}
        section{class:"modal modal--log is-open",role:"dialog",
            div{class:"drawer__head",strong{"预览日志"}span{class:"mono","{id}"}span{class:"spacer"}button{class:"btn btn--icon",title:"关闭",onclick:move |_|page.close(),Icon{icon:LdX,width:14,height:14}}}
            div {class:"drawer__body",
                if let Some(t)=task{
                    div {class:"mono preview-commits","{t.scope} · {t.target}  {t.merged}" br{} "upstream  {t.upstream}  /  infra  {t.infra} " br{} "config  {t.config}"}
                    if let Some(e)=t.error {p{class:"field-error","{e}"}}
                }
                pre{class:"preview-log","{text}"}
            }
        }
    }
}

#[component]
fn Actions(
    disabled: bool,
    save: EventHandler<MouseEvent>,
    #[props(default)] remove: Option<Editor>,
) -> Element {
    let page = use_context::<Page>();
    rsx! {div {class:"drawer__foot",
        if let Some(next)=remove{
            button {class:"btn btn--danger",disabled:(page.busy)(),onclick:move |_|page.open(next.clone()),"移除"}
            span {class:"spacer"}
        }
        button {class:"btn",onclick:move |_|page.close(),"取消"}
        button {class:"btn btn--primary",disabled:disabled||(page.busy)(),onclick:move |e|save.call(e),
            if (page.busy)(){"校验并保存中…"}else{"保存"}
        }
    }}
}
#[component]
fn ProjectEditor(value: PreviewProject) -> Element {
    let page = use_context::<Page>();
    let new = value.project_id.is_empty();
    let baseline = use_signal(|| (page.doc)().catalog);
    let mut draft = use_signal(|| value);
    let mut next = baseline();
    let projects = page.settings.read().projects.clone();
    let selected = projects.iter().find(|s| s.id == draft().project_id);
    let remove = if !new
        && !next
            .lines
            .iter()
            .any(|l| l.project_id == draft().project_id)
    {
        next.projects.retain(|p| p.project_id != draft().project_id);
        Some(Editor::Remove(page.project_name(&draft().project_id), next))
    } else {
        None
    };
    rsx! {
        ModalFrame{title:"预览项目".to_string(),on_cancel:move |_|page.close(),
            label {class:"field",span{class:"field__label","项目"}
                select {class:"input",disabled:!new,value:"{draft().project_id}",onchange:move |e|draft.write().project_id=e.value(),
                    option {value:"","选择已有项目"}
                    for p in projects.iter().filter(|p|!new||!baseline.read().projects.iter().any(|x|x.project_id==p.id)){
                        option{value:p.id.clone(),"{p.name}"}
                    }
                }
            }
            if let Some(p)=selected{small{class:"mono preview-commits","upstream · {p.git_url}"}}
            label{class:"field",span{class:"field__label","项目路径"} input {class:"input",placeholder:"red",value:"{draft().slug}",oninput:move |e|draft.write().slug=e.value()}}
            label{class:"field",span{class:"field__label","预览仓库 origin"} input {class:"input",placeholder:"不含凭据的仓库地址",value:"{draft().origin}",oninput:move |e|draft.write().origin=e.value()}}
            label{class:"field",span{class:"field__label","基础分支"} input {class:"input",value:"{draft().infra_branch}",oninput:move |e|draft.write().infra_branch=e.value()}}
            p {class:"section-copy","完整构建将合并基础分支，并推送到预览仓库的测试分支。"}
            Actions{disabled:draft().project_id.is_empty()||draft().slug.is_empty()||draft().origin.is_empty()||draft().infra_branch.is_empty(),remove,
                save:move |_|{
                    let mut c=baseline();
                    if let Some(p)=c.projects.iter_mut().find(|p|p.project_id==draft().project_id){*p=draft()}else{c.projects.push(draft())}
                    page.save(c)
                }
            }
        }
    }
}
#[component]
fn LineEditor(value: VersionLine) -> Element {
    let page = use_context::<Page>();
    let baseline = use_signal(|| (page.doc)().catalog);
    let mut draft = use_signal(|| value);
    let mut next = baseline();
    let remove = if !draft().id.is_empty()
        && !next
            .environments
            .iter()
            .any(|e| e.version_line_id == draft().id)
    {
        next.lines.retain(|l| l.id != draft().id);
        Some(Editor::Remove(draft().name, next))
    } else {
        None
    };
    rsx! {
        ModalFrame{title:"版本线".to_string(),on_cancel:move |_|page.close(),
            label{class:"field",span{class:"field__label","版本线路径"} input {class:"input",placeholder:"1.0.0",value:"{draft().name}",oninput:move |e|draft.write().name=e.value()}}
            label{class:"field",span{class:"field__label","新环境的默认游戏版本"}input {class:"input",value:"{draft().base_version}",oninput:move |e|draft.write().base_version=e.value()}}
            Actions{disabled:draft().name.is_empty()||draft().base_version.is_empty(),remove,
                save:move |_|{
                    let mut c=baseline();
                    if let Some(l)=c.lines.iter_mut().find(|l|l.id==draft().id){*l=draft()}else{c.lines.push(draft())}
                    page.save(c);
                }
            }
        }
    }
}
#[component]
fn ScheduleEditor() -> Element {
    let page = use_context::<Page>();
    let mut draft = use_signal(|| (page.doc)().catalog);
    let bots = page.settings.read().feishu_bots.clone();
    rsx! {
        ModalFrame{title:"每日检查与通知".to_string(),on_cancel:move |_|page.close(),
            label {input{r#type:"checkbox",checked:draft().enabled,onchange:move |e|draft.write().enabled=e.checked()}" 每日检查未冻结的环境"}
            label{class:"field",span{class:"field__label","构建机本地时间"} input {class:"input",r#type:"time",value:"{draft().time}",oninput:move |e|draft.write().time=e.value()}}
            p{class:"section-copy","业务分支或基础分支有新提交时执行完整构建。仅配置变化时请手动更新。"}
            strong{"飞书通知"}
            if bots.is_empty(){small{"请先在设置中添加飞书机器人。"}}
            for bot in bots{
                label{input{r#type:"checkbox",checked:draft().bot_ids.contains(&bot.id),onchange:move|e|{
                    draft.write().bot_ids.retain(|id|id!=&bot.id);
                    if e.checked(){draft.write().bot_ids.push(bot.id.clone())}
                }}" {bot.name}"}
            }
            Actions{disabled:draft().enabled&&draft().time.is_empty(),save:move |_|page.save(draft())}
        }
    }
}

fn choice(channel: &str, branch: &str) -> String {
    if channel.is_empty() || branch.is_empty() {
        String::new()
    } else {
        json!([channel, branch]).to_string()
    }
}

#[component]
fn EnvironmentEditor(value: Environment) -> Element {
    let page = use_context::<Page>();
    let baseline = use_signal(|| (page.doc)().catalog);
    let mut draft = use_signal(|| value);
    let seed = baseline();
    let Some((p, _)) = seed.parents(&draft()) else {
        return rsx! {};
    };
    let id = use_signal(|| api::encode_query(&p.project_id));
    let mut branches = use_signal(Vec::<String>::new);
    let mut channels = use_signal(Vec::<Channel>::new);
    let mut loading = use_signal(|| true);
    let mut error = use_signal(String::new);
    let mut revision = use_signal(|| 0u32);
    let mut generation = use_signal(|| 0u32);
    let mut branch = use_signal(|| draft().branch);
    use_effect(move || {
        let _ = revision();
        spawn(async move {
            match api::get::<Vec<String>>(&format!("/api/preview/branches?projectId={}", id()))
                .await
            {
                Ok(items) => {
                    if !branch().is_empty() && !items.contains(&branch()) {
                        branch.set(String::new());
                        error.set("原项目分支已失效，请重新选择".to_owned())
                    }
                    branches.set(items);
                }
                Err(e) => error.set(e),
            }
        });
    });
    use_effect(move || {
        let _ = revision();
        let selected = branch();
        let ticket = *generation.peek() + 1;
        generation.set(ticket);
        channels.set(Vec::new());
        loading.set(!selected.is_empty());
        error.set(String::new());
        if selected.is_empty() {
            return;
        }
        spawn(async move {
            let url = format!(
                "/api/preview/channels?projectId={}&branch={}",
                id(),
                api::encode_query(&selected)
            );
            let result = api::get::<Vec<Channel>>(&url).await;
            if ticket != *generation.peek() {
                return;
            }
            match result {
                Ok(items) => {
                    if !draft().config_name.is_empty()
                        && !items.iter().any(|x| {
                            x.name == draft().config_name
                                && x.branches.contains(&draft().config_branch)
                        })
                    {
                        draft.write().config_name.clear();
                        draft.write().config_branch.clear();
                        error.set("原配置分支已失效，请重新选择".into());
                    }
                    if items.is_empty() {
                        error.set("项目分支没有可用的配置渠道".into())
                    }
                    channels.set(items);
                }
                Err(e) => error.set(e),
            }
            loading.set(false);
        });
    });
    let mut next = baseline();
    let remove = if draft().id.is_empty() {
        None
    } else {
        next.environments.retain(|e| e.id != draft().id);
        Some(Editor::Remove(draft().name, next))
    };
    let selected = choice(&draft().config_name, &draft().config_branch);
    let valid = branches.read().contains(&branch())
        && channels
            .read()
            .iter()
            .any(|c| c.name == draft().config_name && c.branches.contains(&draft().config_branch));
    let prefix = seed.scope(&draft()).unwrap_or_default();
    rsx! {
        ModalFrame{title:"预览环境".to_string(),on_cancel:move |_|page.close(),
            label{class:"field",span{class:"field__label","环境路径"} input {class:"input",placeholder:"red / test / dev",value:"{draft().name}",oninput:move |e|draft.write().name=e.value()}}
            small {class:"mono preview-commits","{PUBLIC_BASE}/{prefix}/entry/"}
            label {class:"field",span {class:"field__label","项目分支 · upstream"}
                select{class:"input",value:branch(),onchange:move |e|{
                    let value=e.value();
                    if value!=branch(){
                        draft.write().config_name.clear();
                        draft.write().config_branch.clear();
                        draft.write().branch=value.clone();
                        branch.set(value);
                    }
                },
                    option{value:"","选择项目分支"}
                    for b in branches(){option{key:"{b}",value:b.clone(),selected:b==branch(),"{b}"}}
                }
            }
            label {class:"field",span{class:"field__label","配置渠道与分支"}
                select{class:"input",disabled:loading()||channels.read().is_empty(),value:selected.clone(),onchange:move|e|{
                    let [name,b]=serde_json::from_str::<[String;2]>(&e.value()).unwrap_or_default();
                    draft.write().config_name=name;
                    draft.write().config_branch=b;
                    error.set(String::new());
                },
                    option{value:"",if loading(){"正在读取配置仓库…"}else{"选择渠道和分支"}}
                    for group in channels(){
                        optgroup{label:group.name.clone(),
                            if let Some(err)=group.error{option{disabled:true,"{err}"}}
                            for b in group.branches{
                                option{value:choice(&group.name,&b),selected:selected==choice(&group.name,&b),"{group.name} / {b}"}
                            }
                        }
                    }
                }
            }
            if !error().is_empty(){p{class:"field-error","{error}"}}
            button {class:"btn btn--sm btn--ghost",onclick:move |_|revision+=1,Icon{width:13,height:13,icon:LdRefreshCw}"重新读取分支"}
            label{class:"field",span{class:"field__label","游戏版本"}input{class:"input",value:"{draft().version}",oninput:move|e|draft.write().version=e.value()}}
            label{class:"field",span{class:"field__label","备注"}input{class:"input",value:"{draft().remark}",oninput:move|e|draft.write().remark=e.value()}}
            Actions{disabled:!valid||loading()||draft().name.is_empty()||draft().version.is_empty(),remove,
                save:move |_|{
                    let mut c=baseline();
                    if let Some(env)=c.environments.iter_mut().find(|e|e.id==draft().id){*env=draft()}else{c.environments.push(draft())}
                    page.save(c);
                }
            }
        }
    }
}
