//! One writer publishes immutable trees. The only mutable object is current.json.
//! Neither SSH credentials nor signed URLs are part of a public response.
use futures_util::{StreamExt, TryStreamExt, stream};
use reqwest::{Client, Response, StatusCode, header};
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle, actions::ListObjectsV2};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::Path, time::Duration};
use uuid::Uuid;

const TTL: Duration = Duration::from_secs(120);
const PARALLEL: usize = 8;
const RETAIN: usize = 3;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("预览对象存储请求失败 (HTTP {0})")]
    Status(StatusCode),
    #[error("预览对象存储不可达或请求超时")]
    Network,
    #[error("发布清单写入结果待核实")]
    CommitUnconfirmed,
    #[error("无效的预览存储配置、资源路径或发布清单")]
    Invalid,
    #[error("读取预览文件失败: {0}")]
    Io(#[from] std::io::Error),
    #[error("预览清单序列化失败: {0}")]
    Json(#[from] serde_json::Error),
    #[error("上传校验失败: {0}")]
    Verify(String),
}
impl From<reqwest::Error> for Error {
    fn from(_: reqwest::Error) -> Self {
        Self::Network
    }
}
type Result<T> = std::result::Result<T, Error>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StoreConfig {
    pub endpoint: String,
    pub bucket: String,
    pub access_key: String,
    pub secret_key: String,
}
#[derive(Clone)]
pub struct Store {
    http: Client,
    bucket: Bucket,
    creds: Credentials,
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 96
        && !name.starts_with('.')
        && !name.ends_with('.')
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub fn valid_key(key: &str) -> bool {
    key.len() <= 1024
        && key.split('/').all(|seg| {
            !matches!(seg, "" | "." | "..")
                && !seg.contains(['\\', '\0'])
                && !seg.chars().any(char::is_control)
        })
}
pub fn valid_scope(scope: &str) -> bool {
    scope.split('/').count() == 3 && scope.split('/').all(valid_name)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Release {
    pub execution: Uuid,
    pub game: Uuid,
    pub version: String,
    pub resource: u32,
    pub width: u32,
    pub height: u32,
    pub upstream: String,
    pub infra: String,
    pub config: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct Manifest {
    pub releases: Vec<Release>,
    #[serde(skip)]
    etag: Option<String>,
}
impl Manifest {
    pub fn current(&self) -> Option<&Release> {
        self.releases.first()
    }
    pub fn object(&self, scope: &str, area: &str, file: &str) -> Result<String> {
        if !valid_scope(scope) || !valid_key(file) {
            return Err(Error::Invalid);
        }
        let r = self.current().ok_or(Error::Invalid)?;
        match (area, file) {
            ("entry", "src/settings.json") => {
                Ok(format!("{scope}/runs/{}/settings.json", r.execution))
            }
            ("entry", _) => Ok(format!("{scope}/runs/{}/game/{file}", r.game)),
            ("db", _) => Ok(format!("{scope}/runs/{}/db/{file}", r.execution)),
            _ => Err(Error::Invalid),
        }
    }
    fn promote(&self, r: Release) -> Result<Self> {
        if !valid_name(&r.version)
            || r.resource == 0
            || self.current().is_some_and(|p| p.resource >= r.resource)
            || (r.game != r.execution && self.current().is_none_or(|p| p.game != r.game))
            || self
                .releases
                .iter()
                .any(|p| p.execution == r.execution || p.game == r.execution)
        {
            return Err(Error::Invalid);
        }
        let mut next = self.clone();
        next.releases.insert(0, r);
        next.releases.truncate(RETAIN);
        Ok(next)
    }
    fn protected(&self) -> BTreeSet<Uuid> {
        self.releases
            .iter()
            .flat_map(|r| [r.execution, r.game])
            .collect()
    }
}

pub struct Publication {
    pub scope: String,
    pub prior: Manifest,
    pub release: Release,
}
impl Publication {
    pub fn next(&self) -> Result<Manifest> {
        if !valid_scope(&self.scope) {
            return Err(Error::Invalid);
        }
        self.prior.promote(self.release.clone())
    }
}

impl Store {
    pub fn new(c: StoreConfig) -> Result<Self> {
        if c.access_key.is_empty() || c.secret_key.is_empty() || !valid_name(&c.bucket) {
            return Err(Error::Invalid);
        }
        let bucket = Bucket::new(
            c.endpoint.parse().map_err(|_| Error::Invalid)?,
            UrlStyle::Path,
            c.bucket,
            "us-east-1",
        )
        .map_err(|_| Error::Invalid)?;
        let http = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(TTL)
            .build()?;
        Ok(Self {
            http,
            bucket,
            creds: Credentials::new(c.access_key, c.secret_key),
        })
    }

    pub async fn read(&self, key: &str, range: Option<&str>) -> Result<Option<Response>> {
        if !valid_key(key) {
            return Err(Error::Invalid);
        }
        let url = self.bucket.get_object(Some(&self.creds), key).sign(TTL);
        let mut req = self.http.get(url);
        if let Some(range) = range {
            req = req.header(header::RANGE, range)
        }
        let resp = req.send().await?;
        match resp.status() {
            StatusCode::NOT_FOUND => Ok(None),
            status if status.is_success() => Ok(Some(resp)),
            status => Err(Error::Status(status)),
        }
    }
    pub async fn manifest(&self, scope: &str) -> Result<Manifest> {
        if !valid_scope(scope) {
            return Err(Error::Invalid);
        }
        let Some(resp) = self.read(&format!("{scope}/current.json"), None).await? else {
            return Ok(Manifest::default());
        };
        let tag = resp
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .ok_or(Error::Invalid)?
            .to_owned();
        let mut m: Manifest = serde_json::from_slice(&resp.bytes().await?)?;
        if m.releases.is_empty()
            || m.releases.len() > RETAIN
            || m.releases.iter().any(|r| !valid_name(&r.version))
        {
            return Err(Error::Invalid);
        }
        m.etag = Some(tag);
        Ok(m)
    }
    async fn put(&self, key: &str, bytes: Vec<u8>, previous: Option<&str>) -> Result<()> {
        if !valid_key(key) {
            return Err(Error::Invalid);
        }
        let (h, v) = previous.map_or(("if-none-match", "*"), |tag| ("if-match", tag));
        let mut action = self.bucket.put_object(Some(&self.creds), key);
        action.headers_mut().insert(h, v);
        let resp = self
            .http
            .put(action.sign(TTL))
            .header(h, v)
            .body(bytes)
            .send()
            .await?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(Error::Status(resp.status()))
        }
    }
    async fn upload(&self, key: &str, bytes: Vec<u8>) -> Result<()> {
        self.put(key, bytes.clone(), None).await?;
        let check = self
            .read(key, None)
            .await?
            .ok_or_else(|| Error::Verify(key.into()))?;
        if check.bytes().await?.as_ref() != bytes {
            return Err(Error::Verify(key.into()));
        }
        Ok(())
    }
    /// Stage and read back all files before entering the non-cancellable commit.
    pub async fn stage(
        &self,
        p: &Publication,
        game: Option<&Path>,
        db: &Path,
        settings: Vec<u8>,
    ) -> Result<()> {
        p.next()?;
        if game.is_some() != (p.release.game == p.release.execution)
            || !db.join("db-manifest.json").is_file()
            || game.is_some_and(|g| !g.join("index.html").is_file() || !g.join("assets").is_dir())
            || !serde_json::from_slice::<serde_json::Value>(&settings)?.is_object()
        {
            return Err(Error::Invalid);
        }
        let root = format!("{}/runs/{}", p.scope, p.release.execution);
        let mut uploads = vec![];
        for (area, dir) in [("db", Some(db)), ("game", game)] {
            let Some(dir) = dir else { continue };
            for item in walkdir::WalkDir::new(dir).follow_links(false) {
                let item = item.map_err(std::io::Error::from)?;
                if item.file_type().is_dir() {
                    continue;
                }
                if !item.file_type().is_file() {
                    return Err(Error::Invalid);
                }
                let path = item.into_path();
                let rel = path
                    .strip_prefix(dir)
                    .map_err(|_| Error::Invalid)?
                    .to_str()
                    .ok_or(Error::Invalid)?
                    .replace(std::path::MAIN_SEPARATOR, "/");
                if area == "game" && rel == "src/settings.json" {
                    continue;
                }
                uploads.push((format!("{root}/{area}/{rel}"), path));
            }
        }
        stream::iter(uploads)
            .map(Ok)
            .try_for_each_concurrent(PARALLEL, |(key, path)| async move {
                self.upload(&key, tokio::fs::read(path).await?).await
            })
            .await?;
        self.upload(&format!("{root}/settings.json"), settings)
            .await
    }

    pub async fn commit(&self, p: &Publication) -> Result<()> {
        let next = p.next()?;
        let key = format!("{}/current.json", p.scope);
        // A lost response after a successful PUT must not trigger rollback or deletion.
        if let Err(error) = self
            .put(&key, serde_json::to_vec(&next)?, p.prior.etag.as_deref())
            .await
        {
            let stored = self
                .manifest(&p.scope)
                .await
                .map_err(|_| Error::CommitUnconfirmed)?;
            if stored.current() != Some(&p.release) {
                return Err(error);
            }
        }
        Ok(())
    }
    /// Only remove UUID directories outside the live set. A failed upload or
    /// interrupted cleanup is collected on the next successful publication.
    pub async fn collect(&self, p: &Publication) -> Result<usize> {
        let current = self.manifest(&p.scope).await?;
        if current.current() != Some(&p.release) {
            return Err(Error::Invalid);
        }
        let protected = current.protected();
        let prefix = format!("{}/runs/", p.scope);
        let mut token = None;
        let mut stale = Vec::new();
        loop {
            let mut list = self.bucket.list_objects_v2(Some(&self.creds));
            list.with_prefix(&prefix);
            if let Some(t) = token {
                list.with_continuation_token(t)
            }
            let result = self.http.get(list.sign(TTL)).send().await?;
            if !result.status().is_success() {
                return Err(Error::Status(result.status()));
            }
            let page =
                ListObjectsV2::parse_response(&result.text().await?).map_err(|_| Error::Invalid)?;
            for item in page.contents {
                if let Some((id, _)) = item
                    .key
                    .strip_prefix(&prefix)
                    .and_then(|s| s.split_once('/'))
                    && let Ok(id) = Uuid::parse_str(id)
                    && !protected.contains(&id)
                    && valid_key(&item.key)
                {
                    stale.push(item.key);
                }
            }
            token = page.next_continuation_token;
            if token.is_none() {
                break;
            }
        }
        let count = stale.len();
        stream::iter(stale)
            .map(Ok)
            .try_for_each_concurrent(PARALLEL, |k| async move {
                let url = self.bucket.delete_object(Some(&self.creds), &k).sign(TTL);
                let response = self.http.delete(url).send().await?;
                if response.status().is_success() {
                    Ok(())
                } else {
                    Err(Error::Status(response.status()))
                }
            })
            .await?;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn path_boundaries() {
        assert!(valid_scope("red/1.0.0/red"));
        for bad in ["/x", "../a", "a//b", "a/./b", "a\\b", "a/..", "a/\0"] {
            assert!(!valid_key(bad))
        }
        for bad in ["x/1/z/w", "./1/x", "<a>/b/c", "a/b/..", "a/b/%2e"] {
            assert!(!valid_scope(bad))
        }
    }
    #[test]
    fn config_only_keeps_original_game_and_uses_latest_settings() {
        let game = Uuid::new_v4();
        let mut manifest = Manifest::default();
        let mut ids = vec![];
        for n in 1..=5 {
            let execution = if n == 1 { game } else { Uuid::new_v4() };
            ids.push(execution);
            manifest = manifest
                .promote(Release {
                    execution,
                    game,
                    version: "1.0".into(),
                    resource: n,
                    width: 800,
                    height: 600,
                    upstream: String::new(),
                    infra: String::new(),
                    config: String::new(),
                })
                .unwrap();
        }
        assert_eq!(manifest.releases.len(), 3);
        assert!(manifest.protected().contains(&game));
        assert!(!manifest.protected().contains(&ids[1]));
        for (area, name, expected) in [
            ("db", "a.json", ids[4]),
            ("entry", "src/settings.json", ids[4]),
            ("entry", "index.html", game),
        ] {
            assert!(
                manifest
                    .object("red/1/x", area, name)
                    .unwrap()
                    .contains(&expected.to_string())
            );
        }
        assert!(
            manifest
                .promote(manifest.current().unwrap().clone())
                .is_err()
        );
    }
}

#[cfg(test)]
mod live {
    use super::*;
    use std::fs;

    fn store(name: &str) -> Store {
        let root = std::env::var("CBL_TEST_SECRETS").unwrap();
        Store::new(
            serde_json::from_slice(&fs::read(format!("{root}/{name}.json")).unwrap()).unwrap(),
        )
        .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires an isolated S3 bucket, two scoped identities and gateway"]
    async fn live_publish_and_update() -> Result<()> {
        let w = store("builder");
        let r = store("reader");
        let gateway = std::env::var("CBL_GATEWAY").unwrap();
        let scope = format!("check/1.0/{}", Uuid::new_v4());
        let temp = tempfile::tempdir()?;
        let game = temp.path().join("game");
        let db = temp.path().join("db");
        fs::create_dir_all(game.join("assets"))?;
        fs::create_dir_all(&db)?;
        fs::write(game.join("assets/测试 +#.txt"), b"123")?;
        fs::write(game.join("index.html"), b"<body>preview</body>")?;
        fs::write(db.join("db-manifest.json"), b"{}")?;
        assert!(matches!(
            r.put(&format!("{scope}/denied"), vec![], None).await,
            Err(Error::Status(StatusCode::FORBIDDEN))
        ));
        let mut first = Uuid::nil();
        let mut garbage = 0;
        for n in 1..=5 {
            let id = Uuid::new_v4();
            if n == 1 {
                first = id
            }
            let prior = w.manifest(&scope).await?;
            let p = Publication {
                scope: scope.clone(),
                prior,
                release: Release {
                    execution: id,
                    game: first,
                    version: "1.0".into(),
                    resource: n,
                    width: 1280,
                    height: 720,
                    upstream: "a".into(),
                    infra: "b".into(),
                    config: "c".into(),
                },
            };
            w.stage(
                &p,
                (n == 1).then_some(game.as_path()),
                &db,
                format!("{{\"resVersion\":{n}}}").into_bytes(),
            )
            .await?;
            assert_eq!(r.manifest(&scope).await?.current(), p.prior.current());
            w.commit(&p).await?;
            assert_eq!(r.manifest(&scope).await?.current(), Some(&p.release));
            // A stale concurrent writer must never replace the accepted manifest.
            let mut stale = Publication {
                scope: scope.clone(),
                prior: p.prior.clone(),
                release: p.release.clone(),
            };
            stale.release.execution = Uuid::new_v4();
            if n == 1 {
                stale.release.game = stale.release.execution;
            }
            assert!(w.commit(&stale).await.is_err());
            assert_eq!(r.manifest(&scope).await?.current(), Some(&p.release));
            garbage += w.collect(&p).await?;
        }
        assert!(garbage >= 2);
        let base = format!("{gateway}/{scope}");
        for (path, expected) in [
            ("entry/", "GET_SCENE_TREE".to_owned()),
            ("entry/assets/测试%20%2B%23.txt", "123".into()),
            ("entry/src/settings.json", "\"resVersion\":5".into()),
            ("view/", "构建机离线".into()),
            ("db/", "{}".into()),
        ] {
            let res = reqwest::get(format!("{base}/{path}")).await?;
            assert_eq!(res.status(), 200, "{path}");
            assert!(res.text().await?.contains(&expected), "{path}");
        }
        let offline = reqwest::get(format!("{gateway}/_preview/{scope}/status"))
            .await?
            .json::<serde_json::Value>()
            .await?;
        assert_eq!(offline["success"], false);
        let response = reqwest::Client::new()
            .post(format!("{gateway}/_preview/{scope}/build"))
            .header("origin", &gateway)
            .send()
            .await?;
        assert!(matches!(response.status().as_u16(), 404 | 503));
        for path in [
            "_lan/settings",
            "api/settings",
            "_preview/x/y/z/mcp",
            "api/command",
        ] {
            assert_eq!(
                reqwest::get(format!("{gateway}/{path}")).await?.status(),
                404
            );
        }
        // Delete precisely this test's UUID prefix, never another environment.
        let mut list = w.bucket.list_objects_v2(Some(&w.creds));
        list.with_prefix(format!("{scope}/"));
        let data = w.http.get(list.sign(TTL)).send().await?.text().await?;
        for item in ListObjectsV2::parse_response(&data).unwrap().contents {
            assert!(item.key.starts_with(&format!("{scope}/")));
            w.http
                .delete(w.bucket.delete_object(Some(&w.creds), &item.key).sign(TTL))
                .send()
                .await?
                .error_for_status()?;
        }
        Ok(())
    }
}
