use anyhow::{Context, Result, anyhow, bail};
use reqwest::redirect::Policy;
use reqwest::{Client, Url};
use serenity::builder::{CreateAttachment, CreateMessage};
use serenity::http::Http;
use serenity::model::id::ChannelId;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tracing::warn;
use uuid::Uuid;

pub const MAX_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;
const MAX_TOTAL_ATTACHMENT_BYTES: u64 = 50 * 1024 * 1024;
const MAX_ATTACHMENT_CACHE_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_ATTACHMENTS_PER_MESSAGE: usize = 10;

#[derive(Clone, Debug)]
pub struct RemoteAttachment {
    pub url: String,
    pub filename: String,
    pub size: u64,
    pub content_type: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CachedAttachment {
    pub attachment_id: String,
    pub filename: String,
    pub path: PathBuf,
    pub content_type: Option<String>,
    pub size: u64,
}

pub fn build_http_client() -> Result<Client> {
    Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .redirect(Policy::custom(|attempt| {
            if is_discord_cdn_url(attempt.url()) {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()
        .map_err(|_| anyhow!("could not initialize the attachment HTTP client"))
}

pub async fn cache_attachments(
    client: &Client,
    cache_root: &Path,
    request_uuid: &str,
    attachments: &[RemoteAttachment],
) -> Result<Vec<CachedAttachment>> {
    if attachments.is_empty() {
        return Ok(Vec::new());
    }
    if attachments.len() > MAX_ATTACHMENTS_PER_MESSAGE {
        bail!("Discord message has more than {MAX_ATTACHMENTS_PER_MESSAGE} attachments");
    }
    let total_size = attachments.iter().try_fold(0u64, |total, attachment| {
        if attachment.size > MAX_ATTACHMENT_BYTES {
            bail!("an attachment is larger than the 25 MiB input limit");
        }
        total
            .checked_add(attachment.size)
            .filter(|size| *size <= MAX_TOTAL_ATTACHMENT_BYTES)
            .ok_or_else(|| anyhow!("attachments exceed the 50 MiB request limit"))
    })?;
    Uuid::parse_str(request_uuid)
        .map_err(|_| anyhow!("request attachment directory requires a UUID"))?;
    match tokio::fs::symlink_metadata(cache_root).await {
        Ok(metadata) if metadata.is_dir() && !is_link_or_reparse(&metadata) => {}
        Ok(_) => bail!("attachment cache root is not a regular directory"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tokio::fs::create_dir_all(cache_root)
                .await
                .with_context(|| {
                    format!("could not create attachment cache {}", cache_root.display())
                })?;
            let metadata = tokio::fs::symlink_metadata(cache_root).await?;
            if !metadata.is_dir() || is_link_or_reparse(&metadata) {
                bail!("attachment cache root is not a regular directory");
            }
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "could not inspect attachment cache {}",
                    cache_root.display()
                )
            });
        }
    }
    let cached_size = directory_size(cache_root).await?;
    if cached_size.saturating_add(total_size) > MAX_ATTACHMENT_CACHE_BYTES {
        bail!("the attachment cache has reached its 1 GiB limit");
    }

    let request_dir = cache_root.join(request_uuid);
    tokio::fs::create_dir(&request_dir).await.with_context(|| {
        format!(
            "could not create request attachment cache {}",
            request_dir.display()
        )
    })?;
    let root_metadata = tokio::fs::symlink_metadata(cache_root)
        .await
        .with_context(|| {
            format!(
                "could not inspect attachment cache {}",
                cache_root.display()
            )
        })?;
    let request_metadata = tokio::fs::symlink_metadata(&request_dir)
        .await
        .with_context(|| {
            format!(
                "could not inspect request attachment cache {}",
                request_dir.display()
            )
        })?;
    if is_link_or_reparse(&root_metadata) || !root_metadata.is_dir() {
        bail!("attachment cache root is not a regular directory");
    }
    if is_link_or_reparse(&request_metadata) || !request_metadata.is_dir() {
        bail!("request attachment cache is not a regular directory");
    }
    let canonical_root = cache_root.canonicalize().with_context(|| {
        format!(
            "could not resolve attachment cache {}",
            cache_root.display()
        )
    })?;
    let canonical_request_dir = request_dir.canonicalize().with_context(|| {
        format!(
            "could not resolve request attachment cache {}",
            request_dir.display()
        )
    })?;
    if !canonical_request_dir.starts_with(&canonical_root) {
        bail!("request attachment cache is outside the attachment cache root");
    }

    let mut cached = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        match cache_one(client, &request_dir, attachment).await {
            Ok(value) => cached.push(value),
            Err(error) => {
                for item in &cached {
                    let _ = tokio::fs::remove_file(&item.path).await;
                }
                let _ = tokio::fs::remove_dir(&request_dir).await;
                return Err(error);
            }
        }
    }
    Ok(cached)
}

pub async fn cleanup_expired_cached_paths(
    cache_root: &Path,
    candidates: &[String],
) -> Result<Vec<String>> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    if !tokio::fs::try_exists(cache_root).await.with_context(|| {
        format!(
            "could not inspect attachment cache {}",
            cache_root.display()
        )
    })? {
        return Ok(candidates.to_vec());
    }
    let root_metadata = tokio::fs::symlink_metadata(cache_root)
        .await
        .with_context(|| {
            format!(
                "could not inspect attachment cache {}",
                cache_root.display()
            )
        })?;
    if is_link_or_reparse(&root_metadata) || !root_metadata.is_dir() {
        bail!("attachment cache root is not a regular directory");
    }
    let canonical_root = cache_root.canonicalize().with_context(|| {
        format!(
            "could not resolve attachment cache {}",
            cache_root.display()
        )
    })?;
    let mut cleaned = Vec::new();
    for candidate in candidates {
        let path = PathBuf::from(candidate);
        let metadata = match tokio::fs::symlink_metadata(&path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                cleaned.push(candidate.clone());
                continue;
            }
            Err(_) => continue,
        };
        if is_link_or_reparse(&metadata) || !metadata.is_file() {
            continue;
        }
        let canonical = match path.canonicalize() {
            Ok(path) => path,
            Err(_) => continue,
        };
        if !canonical.starts_with(&canonical_root) {
            continue;
        }
        if tokio::fs::remove_file(&canonical).await.is_err() {
            continue;
        }
        if let Some(parent) = canonical.parent() {
            let _ = tokio::fs::remove_dir(parent).await;
        }
        cleaned.push(candidate.clone());
    }
    Ok(cleaned)
}

pub async fn cleanup_unreferenced_cached_paths(
    cache_root: &Path,
    referenced_paths: &[String],
) -> Result<usize> {
    if !tokio::fs::try_exists(cache_root).await.with_context(|| {
        format!(
            "could not inspect attachment cache {}",
            cache_root.display()
        )
    })? {
        return Ok(0);
    }
    let root_metadata = tokio::fs::symlink_metadata(cache_root)
        .await
        .with_context(|| {
            format!(
                "could not inspect attachment cache {}",
                cache_root.display()
            )
        })?;
    if is_link_or_reparse(&root_metadata) || !root_metadata.is_dir() {
        bail!("attachment cache root is not a regular directory");
    }
    let canonical_root = cache_root.canonicalize().with_context(|| {
        format!(
            "could not resolve attachment cache {}",
            cache_root.display()
        )
    })?;

    let mut referenced = HashSet::new();
    for candidate in referenced_paths {
        if let Ok(path) = PathBuf::from(candidate).canonicalize()
            && path.starts_with(&canonical_root)
        {
            referenced.insert(path);
        }
    }

    let mut pending = vec![canonical_root.clone()];
    let mut directories = Vec::new();
    let mut orphan_files = Vec::new();
    while let Some(directory) = pending.pop() {
        let mut entries = tokio::fs::read_dir(&directory)
            .await
            .with_context(|| format!("could not scan attachment cache {}", directory.display()))?;
        while let Some(entry) = entries
            .next_entry()
            .await
            .with_context(|| format!("could not scan attachment cache {}", directory.display()))?
        {
            let path = entry.path();
            let metadata = match tokio::fs::symlink_metadata(&path).await {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("could not inspect cached item {}", path.display())
                    });
                }
            };
            if is_link_or_reparse(&metadata) {
                continue;
            }
            if metadata.is_dir() {
                if let Ok(canonical) = path.canonicalize()
                    && canonical.starts_with(&canonical_root)
                {
                    directories.push(canonical.clone());
                    pending.push(canonical);
                }
            } else if metadata.is_file()
                && let Ok(canonical) = path.canonicalize()
                && canonical.starts_with(&canonical_root)
                && !referenced.contains(&canonical)
            {
                orphan_files.push(canonical);
            }
        }
    }

    let mut removed = 0usize;
    for path in orphan_files {
        if tokio::fs::remove_file(&path).await.is_ok() {
            removed += 1;
        }
    }
    directories.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for directory in directories {
        let _ = tokio::fs::remove_dir(directory).await;
    }
    Ok(removed)
}

async fn cache_one(
    client: &Client,
    request_dir: &Path,
    attachment: &RemoteAttachment,
) -> Result<CachedAttachment> {
    if attachment.size > MAX_ATTACHMENT_BYTES {
        bail!("an attachment is larger than the 25 MiB input limit");
    }
    let url =
        Url::parse(&attachment.url).map_err(|_| anyhow!("Discord attachment URL is invalid"))?;
    if !is_discord_cdn_url(&url) {
        bail!("Discord attachment URL is outside the allowed CDN hosts");
    }
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|_| anyhow!("could not download an attachment from the Discord CDN"))?;
    if !response.status().is_success() {
        bail!("Discord CDN returned an unsuccessful attachment response");
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_ATTACHMENT_BYTES)
    {
        bail!("Discord CDN attachment exceeds the 25 MiB input limit");
    }

    let file_uuid = Uuid::new_v4();
    let attachment_id = file_uuid.to_string();
    let extension = Path::new(&attachment.filename)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .map(|value| {
            value
                .chars()
                .filter(|character| character.is_ascii_alphanumeric())
                .take(10)
                .collect::<String>()
                .to_ascii_lowercase()
        })
        .filter(|value| !value.is_empty());
    let stored_name = extension.map_or_else(
        || file_uuid.simple().to_string(),
        |extension| format!("{}.{extension}", file_uuid.simple()),
    );
    let path = request_dir.join(stored_name);
    let mut file = tokio::fs::File::create(&path)
        .await
        .with_context(|| format!("could not create cached attachment {}", path.display()))?;
    let download_result = async {
        let mut total = 0u64;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow!("could not read the Discord CDN attachment response"))?
        {
            total = total
                .checked_add(chunk.len() as u64)
                .filter(|size| *size <= MAX_ATTACHMENT_BYTES)
                .ok_or_else(|| anyhow!("Discord CDN attachment exceeds the 25 MiB input limit"))?;
            file.write_all(&chunk)
                .await
                .with_context(|| format!("could not write cached attachment {}", path.display()))?;
        }
        file.flush()
            .await
            .with_context(|| format!("could not flush cached attachment {}", path.display()))?;
        if total != attachment.size {
            bail!("downloaded attachment size did not match Discord metadata");
        }
        Ok(total)
    }
    .await;
    let size = match download_result {
        Ok(size) => size,
        Err(error) => {
            drop(file);
            let _ = tokio::fs::remove_file(&path).await;
            return Err(error);
        }
    };

    Ok(CachedAttachment {
        attachment_id,
        filename: attachment.filename.clone(),
        path,
        content_type: attachment.content_type.clone(),
        size,
    })
}

fn is_discord_cdn_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(
            url.host_str(),
            Some("cdn.discordapp.com" | "media.discordapp.net")
        )
}

fn is_link_or_reparse(metadata: &std::fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn sanitize_filename(value: &str) -> String {
    let mut name = value
        .chars()
        .filter(|character| {
            !character.is_control()
                && !matches!(
                    character,
                    '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
                )
        })
        .take(100)
        .collect::<String>();
    name = name.trim().trim_matches('.').to_owned();
    if name.is_empty() || name == "." || name == ".." {
        "attachment".to_owned()
    } else {
        name
    }
}

pub fn compose_prompt(prompt: &str, attachments: &[CachedAttachment]) -> String {
    if attachments.is_empty() {
        return prompt.to_owned();
    }
    let mut result = prompt.to_owned();
    if !result.is_empty() {
        result.push_str("\n\n");
    }
    result.push_str("--- Discord 첨부 파일 ---\n");
    if prompt.trim().is_empty() {
        result.push_str("사용자가 메시지 본문 없이 파일만 첨부했습니다. 파일을 확인하고 필요한 작업을 물어보세요.\n");
    }
    for attachment in attachments {
        let name = sanitize_filename(&attachment.filename);
        let content_type = attachment
            .content_type
            .as_deref()
            .map(sanitize_content_type)
            .unwrap_or_else(|| "unknown".to_owned());
        result.push_str(&format!(
            "- 파일명: {name}\n  형식: {content_type}\n  로컬 경로: <{}>\n",
            attachment.path.display()
        ));
    }
    result
}

fn sanitize_content_type(value: &str) -> String {
    value
        .chars()
        .filter(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '/' | '+' | '-' | '.' | '_')
        })
        .take(100)
        .collect::<String>()
        .trim_matches('/')
        .to_owned()
}

async fn directory_size(root: &Path) -> Result<u64> {
    if !tokio::fs::try_exists(root)
        .await
        .with_context(|| format!("could not inspect attachment cache {}", root.display()))?
    {
        return Ok(0);
    }
    let root_metadata = tokio::fs::symlink_metadata(root)
        .await
        .with_context(|| format!("could not inspect attachment cache {}", root.display()))?;
    if is_link_or_reparse(&root_metadata) || !root_metadata.is_dir() {
        bail!("attachment cache root is not a regular directory");
    }
    let mut pending = vec![root.to_path_buf()];
    let mut size = 0u64;
    while let Some(directory) = pending.pop() {
        let mut entries = tokio::fs::read_dir(&directory)
            .await
            .with_context(|| format!("could not scan attachment cache {}", directory.display()))?;
        while let Some(entry) = entries
            .next_entry()
            .await
            .with_context(|| format!("could not scan attachment cache {}", directory.display()))?
        {
            let metadata = tokio::fs::symlink_metadata(entry.path())
                .await
                .with_context(|| {
                    format!("could not inspect cached item {}", entry.path().display())
                })?;
            if is_link_or_reparse(&metadata) {
                continue;
            }
            if metadata.is_dir() {
                pending.push(entry.path());
            } else if metadata.is_file() {
                size = size
                    .checked_add(metadata.len())
                    .ok_or_else(|| anyhow!("attachment cache size exceeded the supported range"))?;
            }
        }
    }
    Ok(size)
}

pub fn requested_file_path(project_root: &Path, requested_path: &str) -> PathBuf {
    let requested = Path::new(requested_path);
    if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        project_root.join(requested)
    }
}

pub async fn prepare_local_file(path: &Path) -> Result<CreateAttachment> {
    CreateAttachment::path(path)
        .await
        .with_context(|| format!("could not read requested file {}", path.display()))
}

pub async fn send_prepared_file(
    http: &Http,
    channel: ChannelId,
    attachment: CreateAttachment,
) -> Result<u64> {
    channel
        .send_message(
            http,
            CreateMessage::new()
                .add_file(attachment)
                .allowed_mentions(serenity::builder::CreateAllowedMentions::new()),
        )
        .await
        .context("could not upload the requested file to Discord")
        .map(|message| message.id.get())
}

pub fn warn_cache_failure(error: &anyhow::Error) {
    warn!("Discord attachment processing failed: {error:#}");
}

#[cfg(test)]
mod tests {
    use super::{
        CachedAttachment, cleanup_expired_cached_paths, cleanup_unreferenced_cached_paths,
        compose_prompt, is_discord_cdn_url, sanitize_content_type, sanitize_filename,
    };
    use std::fs;
    use uuid::Uuid;

    #[tokio::test]
    async fn removes_unreferenced_cache_files_and_preserves_recorded_paths() {
        let directory = std::env::temp_dir().join(format!("discodex-cache-{}", Uuid::new_v4()));
        let cache_root = directory.join("attachments");
        let request_dir = cache_root.join("request-1");
        fs::create_dir_all(&request_dir).expect("create request cache directory");
        let referenced = request_dir.join("input.txt");
        let orphaned = request_dir.join("partial.bin");
        fs::write(&referenced, "keep").expect("write referenced file");
        fs::write(&orphaned, "partial download").expect("write orphan file");

        let removed = cleanup_unreferenced_cached_paths(
            &cache_root,
            &[referenced.to_string_lossy().into_owned()],
        )
        .await
        .expect("clean orphan files");

        assert_eq!(removed, 1);
        assert!(referenced.is_file());
        assert!(!orphaned.exists());
        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[tokio::test]
    async fn expired_cache_cleanup_never_removes_paths_outside_the_cache_root() {
        let directory =
            std::env::temp_dir().join(format!("discodex-cache-boundary-{}", Uuid::new_v4()));
        let cache_root = directory.join("attachments");
        let outside_file = directory.join("keep.txt");
        fs::create_dir_all(&cache_root).expect("create cache root");
        fs::write(&outside_file, "keep").expect("write outside file");

        let cleaned = cleanup_expired_cached_paths(
            &cache_root,
            &[outside_file.to_string_lossy().into_owned()],
        )
        .await
        .expect("clean expired cache paths");

        assert!(cleaned.is_empty());
        assert_eq!(
            fs::read_to_string(&outside_file).expect("read outside file"),
            "keep"
        );
        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn rejects_a_junction_used_as_the_cache_root() {
        use super::cleanup_expired_cached_paths;
        use std::process::Command;

        let directory =
            std::env::temp_dir().join(format!("discodex-cache-junction-{}", Uuid::new_v4()));
        let target = directory.join("target");
        let cache_root = directory.join("attachments");
        fs::create_dir_all(&target).expect("create junction target");
        let protected = target.join("keep.txt");
        fs::write(&protected, "keep").expect("write protected file");

        let status = Command::new("cmd.exe")
            .args([
                "/C",
                "mklink",
                "/J",
                cache_root.to_str().expect("junction path is Unicode"),
                target.to_str().expect("target path is Unicode"),
            ])
            .status()
            .expect("create a temporary Windows junction");
        assert!(
            status.success(),
            "mklink /J should create the cache junction"
        );

        let candidate = protected.to_string_lossy().into_owned();
        let result = cleanup_expired_cached_paths(&cache_root, &[candidate]).await;
        assert!(result.is_err(), "cache cleanup must reject a junction root");
        assert_eq!(
            fs::read_to_string(&protected).expect("read protected file"),
            "keep"
        );

        fs::remove_dir(&cache_root).expect("remove temporary junction");
        fs::remove_dir_all(directory).expect("remove temporary junction target");
    }

    #[tokio::test]
    async fn prepares_existing_local_files_and_rejects_missing_files() {
        let directory =
            std::env::temp_dir().join(format!("discodex-file-prepare-{}", Uuid::new_v4()));
        fs::create_dir_all(&directory).expect("create temporary file directory");
        let existing = directory.join("result.txt");
        let missing = directory.join("missing.txt");
        fs::write(&existing, "synthetic file").expect("write synthetic file");

        assert!(super::prepare_local_file(&existing).await.is_ok());
        assert!(super::prepare_local_file(&missing).await.is_err());
        fs::remove_dir_all(directory).expect("remove temporary file directory");
    }

    #[test]
    fn accepts_only_https_urls_on_the_two_discord_cdn_hosts() {
        for value in [
            "https://cdn.discordapp.com/attachments/1/file.png",
            "https://media.discordapp.net/attachments/1/file.png",
        ] {
            assert!(is_discord_cdn_url(
                &reqwest::Url::parse(value).expect("valid URL")
            ));
        }
        for value in [
            "http://cdn.discordapp.com/attachments/1/file.png",
            "https://cdn.discordapp.com.evil.test/file.png",
            "https://user@cdn.discordapp.com/file.png",
            "https://cdn.discordapp.com:444/file.png",
            "https://example.com/file.png",
        ] {
            assert!(!is_discord_cdn_url(
                &reqwest::Url::parse(value).expect("valid URL")
            ));
        }
    }

    #[test]
    fn sanitizes_attachment_metadata_without_changing_the_original_prompt() {
        assert_eq!(sanitize_filename("../unsafe:name?.png"), "unsafename.png");
        assert_eq!(sanitize_filename("..."), "attachment");
        assert_eq!(
            sanitize_content_type("image/png; evil=true"),
            "image/pngeviltrue"
        );
        let attachment = CachedAttachment {
            attachment_id: "test-attachment".to_owned(),
            filename: "../diagram.png".to_owned(),
            path: std::path::PathBuf::from("C:\\cache\\file.png"),
            content_type: Some("image/png".to_owned()),
            size: 12,
        };
        let prompt = compose_prompt("Keep this exact text.", &[attachment]);
        assert!(prompt.starts_with("Keep this exact text.\n\n--- Discord 첨부 파일 ---"));
        assert!(prompt.contains("파일명: diagram.png"));
        assert!(prompt.contains("형식: image/png"));
        assert!(prompt.contains("<C:\\cache\\file.png>"));
    }

    #[test]
    fn resolves_relative_and_absolute_attachment_paths_without_scope_checks() {
        use super::requested_file_path;

        let directory = std::env::temp_dir().join(format!("discodex-files-{}", Uuid::new_v4()));
        let project_root = directory.join("project");
        let outside_file = directory.join("private.txt");
        fs::create_dir_all(project_root.join("target")).expect("create project directory");
        fs::write(project_root.join("target/result.txt"), "safe result")
            .expect("write project file");
        fs::write(&outside_file, "private result").expect("write outside file");

        let relative = requested_file_path(&project_root, "target/result.txt");
        let absolute = requested_file_path(
            &project_root,
            &project_root.join("target/result.txt").to_string_lossy(),
        );
        assert_eq!(relative, absolute);
        let relative_outside = requested_file_path(&project_root, "../private.txt");
        assert_eq!(relative_outside, project_root.join("../private.txt"));
        let absolute_outside = requested_file_path(&project_root, &outside_file.to_string_lossy());
        assert_eq!(absolute_outside, outside_file);
        assert_eq!(
            requested_file_path(&project_root, "target"),
            project_root.join("target")
        );
        assert_eq!(
            requested_file_path(&project_root, "missing.bin"),
            project_root.join("missing.bin")
        );

        fs::remove_dir_all(directory).expect("remove test directory");
    }
    #[test]
    fn attachment_only_prompt_explains_that_the_file_is_the_request() {
        let prompt = compose_prompt(
            "",
            &[CachedAttachment {
                attachment_id: "test-attachment".to_owned(),
                filename: "input.txt".to_owned(),
                path: std::path::PathBuf::from("C:\\cache\\input.txt"),
                content_type: Some("text/plain".to_owned()),
                size: 4,
            }],
        );
        assert!(prompt.starts_with("--- Discord 첨부 파일 ---\n"));
        assert!(prompt.contains("본문 없이 파일만 첨부했습니다"));
        assert!(prompt.contains("input.txt"));
    }
}
