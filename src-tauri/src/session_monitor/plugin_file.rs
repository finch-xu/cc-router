//! Installs a monitor plugin as one file in a directory the agent auto-loads.
//! Only files carrying `OWNER_MARK` are ours; anything else is never touched.

use std::path::Path;

use tokio::fs;

use crate::error::{AppError, AppResult};

pub(super) const OWNER_MARK: &str = "cc-router-session-monitor:owned";

async fn is_foreign(path: &Path) -> AppResult<bool> {
    match fs::read(path).await {
        Ok(bytes) => Ok(!String::from_utf8_lossy(&bytes).contains(OWNER_MARK)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Writes our plugin file, replacing a previous copy of ours but never someone else's.
pub(super) async fn install(path: &Path, contents: &str) -> AppResult<()> {
    if is_foreign(path).await? {
        return Err(AppError::BadRequest(format!(
            "{} is already used by another plugin",
            path.display()
        )));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await?;
    }
    super::plugin::write_private(path, contents.as_bytes().to_vec()).await
}

/// Removes our plugin file; a missing or foreign file is left as it is.
pub(super) async fn remove(path: &Path) -> AppResult<()> {
    match fs::read(path).await {
        Ok(bytes) if String::from_utf8_lossy(&bytes).contains(OWNER_MARK) => {
            fs::remove_file(path).await?;
            Ok(())
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Compares the first `major.minor[.patch]` found in a `--version` line with `min`.
/// Output without a version never satisfies the minimum.
pub(super) fn version_at_least(output: &str, min: &str) -> bool {
    fn parse(text: &str) -> Option<[u64; 3]> {
        text.split(|c: char| !(c.is_ascii_digit() || c == '.'))
            .filter(|token| token.contains('.'))
            .find_map(|token| {
                let mut parts = token.split('.').filter(|part| !part.is_empty());
                let major = parts.next()?.parse().ok()?;
                let minor = parts.next()?.parse().ok()?;
                let patch = parts.next().map_or(Some(0), |part| part.parse().ok())?;
                Some([major, minor, patch])
            })
    }
    matches!((parse(output), parse(min)), (Some(actual), Some(min)) if actual >= min)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn plugin_file_install_and_clear_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/cc-router-session-monitor.js");
        let contents = format!("// {OWNER_MARK}\nexport default {{}};\n");
        install(&path, &contents).await.unwrap();
        assert_eq!(fs::read_to_string(&path).await.unwrap(), contents);
        // Re-enabling replaces our own file.
        install(&path, &format!("// {OWNER_MARK}\n// v2\n"))
            .await
            .unwrap();
        assert!(fs::read_to_string(&path).await.unwrap().contains("v2"));
        remove(&path).await.unwrap();
        assert!(!path.exists());
        // Removing an absent file is fine.
        remove(&path).await.unwrap();
    }

    #[tokio::test]
    async fn plugin_file_refuses_foreign_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cc-router-session-monitor.js");
        fs::write(&path, "export default {};\n").await.unwrap();
        let error = install(&path, &format!("// {OWNER_MARK}\n"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("already used"), "{error}");
        remove(&path).await.unwrap();
        assert_eq!(
            fs::read_to_string(&path).await.unwrap(),
            "export default {};\n"
        );
    }

    #[test]
    fn enable_refuses_too_old_client() {
        assert!(!version_at_least("0.9.1", "1.0.0"));
        assert!(version_at_least("1.2.0", "1.0.0"));
        assert!(version_at_least("pi 1.2.0", "1.0.0"));
        assert!(version_at_least("1.18.29", "1.18.29"));
        assert!(!version_at_least("1.18.28", "1.18.29"));
        assert!(version_at_least("opencode v1.19.6-beta.1", "1.18.29"));
        assert!(!version_at_least("no version here", "1.0.0"));
    }
}
