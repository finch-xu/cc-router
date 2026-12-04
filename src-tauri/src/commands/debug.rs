//! 调试模式相关命令: 打开 / 清空 dump 目录 (设置页"调试"分组), 以及请求详情页的
//! 「调试落盘」: 按请求 id 列出该次 attempt 的 dump 文件、在文件管理器中显示.
//!
//! 都不依赖 debug_mode 当前是否开启 — 即使关闭, 之前累积的 dump 文件仍可查看 / 清理.
//! 请求 id 即 `attempt_id` (body_dump 文件名里的 uuid), 所以按文件名现查, 不在 DB 里存标记
//! (用户随时可能清空目录).

use std::path::{Path, PathBuf};

use serde::Serialize;
use tauri::AppHandle;
use tracing::info;
use uuid::Uuid;

use crate::db::paths;
use crate::error::{AppError, AppResult};
use crate::observability::body_dump;

/// 打开系统文件管理器到 debug-dumps 目录. 目录不存在时先创建.
#[tauri::command]
pub async fn open_debug_dump_dir(app: AppHandle) -> AppResult<()> {
    let app_data_dir = paths::app_data_dir(&app)?;
    let dir = body_dump::dump_dir(&app_data_dir);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| AppError::internal(format!("创建 debug-dumps 目录失败: {e}")))?;

    let path_str = dir.to_string_lossy().to_string();
    let result = if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(&path_str).spawn()
    } else if cfg!(target_os = "windows") {
        std::process::Command::new("explorer").arg(&path_str).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(&path_str).spawn()
    };

    result.map_err(|e| AppError::internal(format!("打开目录失败: {e}")))?;
    info!(path = %path_str, "opened debug-dumps directory");
    Ok(())
}

/// 清空 debug-dumps 目录下的所有内容. 删整个目录再重建, 保持后续 dump 写盘行为不变.
#[tauri::command]
pub async fn clear_debug_dumps(app: AppHandle) -> AppResult<()> {
    let app_data_dir = paths::app_data_dir(&app)?;
    let dir = body_dump::dump_dir(&app_data_dir);
    if dir.exists() {
        tokio::fs::remove_dir_all(&dir)
            .await
            .map_err(|e| AppError::internal(format!("清空 debug-dumps 失败: {e}")))?;
    }
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| AppError::internal(format!("重建 debug-dumps 目录失败: {e}")))?;
    info!("cleared debug-dumps directory");
    Ok(())
}

/// 某条请求 (attempt) 的一个 dump 文件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DumpFileDto {
    /// 文件名里 uuid 之后、扩展名之前的部分 (client_request / upstream_request / upstream_response / ...)
    pub kind: String,
    pub file_name: String,
    /// 绝对路径
    pub path: String,
    pub size: u64,
    pub modified_ms: Option<i64>,
}

/// 文件名 `<时间>_<uuid>_<kind>.<ext>` 里属于 `id` 的那部分 kind; 不属于返回 None。
fn dump_kind_for(file_name: &str, id: &Uuid) -> Option<String> {
    let marker = format!("_{id}_");
    let at = file_name.find(&marker)?;
    let rest = &file_name[at + marker.len()..];
    let kind = rest.rsplit_once('.').map_or(rest, |(k, _)| k);
    (!kind.is_empty()).then(|| kind.to_string())
}

/// 固定的展示顺序: 翻译前 → 客户端 → 出站 → 上游响应, 未知 kind 排最后。
fn kind_rank(kind: &str) -> u8 {
    match kind {
        "client_chat_completions_request" | "client_responses_request" => 0,
        "client_request" => 1,
        "upstream_request" => 2,
        "upstream_response" => 3,
        _ => 4,
    }
}

/// 扫 `dir` 找属于 `id` 的 dump 文件。目录不存在 = 空列表。
pub fn find_dumps(dir: &Path, id: &Uuid) -> Vec<DumpFileDto> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<DumpFileDto> = rd
        .filter_map(Result::ok)
        .filter_map(|e| {
            let file_name = e.file_name().to_str()?.to_string();
            let kind = dump_kind_for(&file_name, id)?;
            let meta = e.metadata().ok().filter(|m| m.is_file())?;
            let modified_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64);
            Some(DumpFileDto {
                kind,
                path: e.path().to_string_lossy().into_owned(),
                file_name,
                size: meta.len(),
                modified_ms,
            })
        })
        .collect();
    out.sort_by(|a, b| kind_rank(&a.kind).cmp(&kind_rank(&b.kind)).then_with(|| a.file_name.cmp(&b.file_name)));
    out
}

fn parse_request_id(id: &str) -> AppResult<Uuid> {
    Uuid::parse_str(id).map_err(|_| AppError::BadRequest("请求 id 格式不正确".into()))
}

/// 列出某条请求的 dump 文件 (请求详情页「调试落盘」)。
#[tauri::command]
pub async fn list_request_dumps(app: AppHandle, id: String) -> AppResult<Vec<DumpFileDto>> {
    let id = parse_request_id(&id)?;
    let dir = body_dump::dump_dir(&paths::app_data_dir(&app)?);
    Ok(tokio::task::spawn_blocking(move || find_dumps(&dir, &id))
        .await
        .unwrap_or_default())
}

/// 在系统文件管理器中显示某条请求的某个 dump 文件。只收请求 id + kind, 路径由后端自己算,
/// 不接受调用方给的路径。只能从桌面窗口调用 (网页界面是拒绝桩)。
#[tauri::command]
pub async fn reveal_request_dump(app: AppHandle, id: String, kind: String) -> AppResult<()> {
    let id = parse_request_id(&id)?;
    let dir = body_dump::dump_dir(&paths::app_data_dir(&app)?);
    let dir_for_scan = dir.clone();
    let files = tokio::task::spawn_blocking(move || find_dumps(&dir_for_scan, &id))
        .await
        .unwrap_or_default();
    let file = files
        .into_iter()
        .find(|f| f.kind == kind)
        .ok_or_else(|| AppError::BadRequest("找不到这个落盘文件, 可能已被清空".into()))?;
    let path = PathBuf::from(&file.path);
    // 纵深防御: 规范化后必须仍在 dump 目录下 (防符号链接把人带到别处)
    let canon_dir = std::fs::canonicalize(&dir).map_err(|e| AppError::internal(format!("读取 debug-dumps 目录失败: {e}")))?;
    let canon = std::fs::canonicalize(&path).map_err(|e| AppError::internal(format!("读取落盘文件失败: {e}")))?;
    if !canon.starts_with(&canon_dir) {
        return Err(AppError::BadRequest("落盘文件不在 debug-dumps 目录下".into()));
    }
    reveal_in_file_manager(&canon, &canon_dir)?;
    info!(path = %canon.display(), "revealed debug dump file");
    Ok(())
}

/// macOS / Windows 打开文件管理器并选中文件; Linux 先试 FileManager1.ShowItems, 不行就只打开目录。
fn reveal_in_file_manager(file: &Path, dir: &Path) -> AppResult<()> {
    let spawn_err = |e: std::io::Error| AppError::internal(format!("打开文件管理器失败: {e}"));
    if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg("-R").arg(file).spawn().map_err(spawn_err)?;
    } else if cfg!(target_os = "windows") {
        // explorer 要求 `/select,<路径>` 是一个参数; 它的退出码不可靠 (成功也常返回 1), 不看
        let mut arg = std::ffi::OsString::from("/select,");
        arg.push(file.as_os_str());
        std::process::Command::new("explorer").arg(arg).spawn().map_err(spawn_err)?;
    } else {
        let shown = std::process::Command::new("dbus-send")
            .args([
                "--session",
                "--print-reply",
                "--dest=org.freedesktop.FileManager1",
                "--type=method_call",
                "/org/freedesktop/FileManager1",
                "org.freedesktop.FileManager1.ShowItems",
            ])
            .arg(format!("array:string:{}", file_uri(file)))
            .arg("string:")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !shown {
            std::process::Command::new("xdg-open").arg(dir).spawn().map_err(spawn_err)?;
        }
    }
    Ok(())
}

/// 绝对路径 → `file://` URI (按字节百分号编码, 保留 `/` 与 RFC 3986 unreserved)。
fn file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::from("file://");
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_is_extracted_only_for_matching_id() {
        let id = Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap();
        let name = format!("2026-12-04_10-00-00-123_{id}_upstream_response.txt");
        assert_eq!(dump_kind_for(&name, &id).as_deref(), Some("upstream_response"));
        assert_eq!(dump_kind_for(&format!("x_{id}_client_request.json"), &id).as_deref(), Some("client_request"));
        assert_eq!(dump_kind_for(&name, &Uuid::nil()), None);
        assert_eq!(dump_kind_for(&format!("x_{id}_.txt"), &id), None);
    }

    #[test]
    fn find_dumps_filters_by_id_and_orders_by_kind() {
        let tmp = tempfile::TempDir::new().unwrap();
        let id = Uuid::new_v4();
        let other = Uuid::new_v4();
        for (n, body) in [
            (format!("2026-12-04_10-00-00-003_{id}_upstream_response.txt"), "rsp"),
            (format!("2026-12-04_10-00-00-001_{id}_client_request.txt"), "c"),
            (format!("2026-12-04_10-00-00-002_{id}_upstream_request.txt"), "up"),
            (format!("2026-12-04_10-00-00-001_{other}_client_request.txt"), "nope"),
        ] {
            std::fs::write(tmp.path().join(n), body).unwrap();
        }
        let got = find_dumps(tmp.path(), &id);
        let kinds: Vec<_> = got.iter().map(|f| f.kind.as_str()).collect();
        assert_eq!(kinds, ["client_request", "upstream_request", "upstream_response"]);
        assert_eq!(got[2].size, 3);
        assert!(Path::new(&got[0].path).is_absolute());
    }

    #[test]
    fn find_dumps_on_missing_dir_is_empty() {
        assert!(find_dumps(Path::new("/definitely/not/here/debug-dumps"), &Uuid::new_v4()).is_empty());
    }

    #[test]
    fn file_uri_percent_encodes() {
        assert_eq!(file_uri(Path::new("/a b/中.txt")), "file:///a%20b/%E4%B8%AD.txt");
    }

    #[test]
    fn bad_id_is_rejected() {
        assert!(parse_request_id("../../etc").is_err());
    }
}
