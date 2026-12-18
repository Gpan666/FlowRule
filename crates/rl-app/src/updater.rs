//! GitHub Release 更新检查与安装。
//!
//! 用系统自带 curl 发请求(Windows 10+ 自带 curl.exe),不引入 HTTP 依赖。
//! 发布资产固定为 `FlowRule-vX.Y.Z-win-x64-setup.exe`。

use std::process::Command;

use serde::Serialize;

const RELEASES_API: &str = "https://api.github.com/repos/Gpan666/FlowRule/releases/latest";

#[derive(Debug, Clone, Serialize)]
pub struct UpdateInfo {
    pub current: String,
    pub latest: Option<String>,
    pub has_update: bool,
    pub download_url: Option<String>,
    pub notes: Option<String>,
    pub error: Option<String>,
}

/// 把 "1.0.3" / "v1.0.3" 解析成可比较的三元组。
pub fn parse_version(raw: &str) -> (u64, u64, u64) {
    let s = raw.trim().trim_start_matches(['v', 'V']);
    let core = s.split(['-', '+']).next().unwrap_or(s);
    let mut parts = core.split('.');
    let mut get = || parts.next().and_then(|p| p.parse::<u64>().ok()).unwrap_or(0);
    (get(), get(), get())
}

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

fn curl(args: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new("curl")
        .args(["-sSL", "--max-time", "20", "-H", "User-Agent: FlowRule-Updater"])
        .args(args)
        .output()
        .map_err(|e| format!("无法启动 curl: {e}"))?;
    if !output.status.success() {
        return Err(format!("curl 失败: {}", String::from_utf8_lossy(&output.stderr).trim()));
    }
    Ok(output.stdout)
}

/// 查询最新 Release。任何失败都返回带 error 的结构,前端据此静默跳过。
pub fn check() -> UpdateInfo {
    let cur = current_version().to_string();
    let info = UpdateInfo {
        current: cur.clone(),
        latest: None,
        has_update: false,
        download_url: None,
        notes: None,
        error: None,
    };

    let bytes = match curl(&[RELEASES_API]) {
        Ok(b) => b,
        Err(e) => {
            return UpdateInfo { error: Some(e), ..info };
        }
    };
    let json: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            return UpdateInfo { error: Some(format!("解析更新信息失败: {e}")), ..info };
        }
    };
    if json.get("message").is_some() && json.get("tag_name").is_none() {
        return UpdateInfo { error: Some("GitHub API 返回错误".into()), ..info };
    }

    let tag = json.get("tag_name").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if tag.is_empty() {
        return UpdateInfo { error: Some("更新信息缺少版本号".into()), ..info };
    }
    let latest = tag.trim_start_matches(['v', 'V']).to_string();

    let download_url = json
        .get("assets")
        .and_then(|a| a.as_array())
        .and_then(|assets| {
            assets.iter().find_map(|a| {
                let name = a.get("name")?.as_str()?;
                if name.ends_with("-win-x64-setup.exe") {
                    a.get("browser_download_url")?.as_str().map(str::to_string)
                } else {
                    None
                }
            })
        });

    let notes = json.get("body").and_then(|v| v.as_str()).map(str::to_string);
    let has_update = parse_version(&latest) > parse_version(&cur);

    UpdateInfo {
        current: cur,
        latest: Some(latest),
        has_update,
        download_url,
        notes,
        error: None,
    }
}

/// 下载安装包到临时目录并以管理员权限启动安装,随后退出当前进程。
/// 安装器是 NSIS,启动后会自行提权(UAC)。
pub fn download_and_install(url: &str) -> Result<(), String> {
    if !url.starts_with("https://github.com/") {
        return Err("安装包地址不合法".into());
    }
    let path = std::env::temp_dir().join("FlowRule-setup.exe");
    let dest = path.to_string_lossy().to_string();

    let output = Command::new("curl")
        .args(["-sSL", "--max-time", "180", "-o", &dest, url])
        .output()
        .map_err(|e| format!("下载失败: {e}"))?;
    if !output.status.success() {
        return Err("下载安装包失败,请检查网络".into());
    }
    if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) < 100_000 {
        return Err("安装包文件异常".into());
    }

    // 先让本进程退出,安装器再启动,否则 NSIS 覆盖正在运行的 exe 会失败。
    // 用 PowerShell 延时 1.5s 启动安装器(同时触发 UAC)。
    let script = format!(
        "Start-Sleep -Milliseconds 1500; Start-Process -Verb RunAs -FilePath '{}'",
        dest.replace('\'', "''")
    );
    let _ = Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script])
        .spawn();

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comparison() {
        assert_eq!(parse_version("v1.0.3"), (1, 0, 3));
        assert_eq!(parse_version("1.2"), (1, 2, 0));
        assert!(parse_version("v1.0.4") > parse_version("1.0.3"));
        assert!(parse_version("v1.1.0") > parse_version("v1.0.9"));
        assert!(parse_version("v2.0.0") > parse_version("v1.99.99"));
        assert!(parse_version("v1.0.2") < parse_version("v1.0.3"));
    }
}
