//! Lightweight GitHub Releases update checker using native Windows WinHTTP.
//!
//! Checks `https://api.github.com/repos/pedrofgodinho/gain/releases/latest` on a
//! background thread with zero extra HTTP/TLS crates and opens the releases page
//! in the user's default browser when requested.

use semver::Version;
use serde::Deserialize;

pub const RELEASES_PAGE_URL: &str = "https://github.com/pedrofgodinho/gain/releases";

#[cfg(windows)]
const GITHUB_API_HOST: &str = "api.github.com";
#[cfg(windows)]
const GITHUB_API_PATH: &str = "/repos/pedrofgodinho/gain/releases/latest";

/// Result of checking GitHub Releases for a newer version of GainMixer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckResult {
    Available { latest: String, url: String },
    UpToDate,
    Failed(String),
}

#[derive(Debug, Deserialize)]
struct LatestRelease {
    tag_name: String,
    html_url: Option<String>,
}

/// Evaluates a GitHub release tag (e.g. `"v1.1.0"` or `"1.1.0"`) against `current_version`.
pub fn compare_release_tag(
    current_version: &str,
    tag_name: &str,
    html_url: Option<String>,
) -> UpdateCheckResult {
    let current = match Version::parse(current_version.trim().trim_start_matches('v')) {
        Ok(v) => v,
        Err(e) => return UpdateCheckResult::Failed(format!("invalid current version: {e}")),
    };
    let normalized = tag_name.trim().trim_start_matches('v');
    let latest = match Version::parse(normalized) {
        Ok(v) => v,
        Err(e) => return UpdateCheckResult::Failed(format!("invalid release tag '{tag_name}': {e}")),
    };

    if latest > current {
        UpdateCheckResult::Available {
            latest: latest.to_string(),
            url: html_url
                .filter(|u| !u.trim().is_empty())
                .unwrap_or_else(|| RELEASES_PAGE_URL.to_string()),
        }
    } else {
        UpdateCheckResult::UpToDate
    }
}

/// Performs a synchronous HTTPS GET to GitHub Releases API and compares against `CARGO_PKG_VERSION`.
pub fn check_for_update() -> UpdateCheckResult {
    let body = match fetch_latest_release_json() {
        Ok(text) => text,
        Err(err) => return UpdateCheckResult::Failed(err),
    };

    let release: LatestRelease = match serde_json::from_str(&body) {
        Ok(r) => r,
        Err(e) => return UpdateCheckResult::Failed(format!("invalid response: {e}")),
    };

    compare_release_tag(env!("CARGO_PKG_VERSION"), &release.tag_name, release.html_url)
}

#[cfg(windows)]
fn fetch_latest_release_json() -> Result<String, String> {
    use std::ffi::c_void;
    use windows::Win32::Networking::WinHttp::{
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ADDREQ_FLAG_ADD, WINHTTP_FLAG_SECURE,
        WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpAddRequestHeaders,
        WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
        WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    };
    use windows_core::{HSTRING, PCWSTR};

    struct WinHttpHandle(*mut c_void);
    impl Drop for WinHttpHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    let user_agent = HSTRING::from(format!("GainMixer/{}", env!("CARGO_PKG_VERSION")));
    let host = HSTRING::from(GITHUB_API_HOST);
    let path = HSTRING::from(GITHUB_API_PATH);
    let verb = HSTRING::from("GET");
    let headers = HSTRING::from("Accept: application/vnd.github+json\r\n");

    unsafe {
        let session = WinHttpOpen(
            &user_agent,
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return Err("WinHttpOpen failed".into());
        }
        let _session = WinHttpHandle(session);

        let connect = WinHttpConnect(session, &host, 443, 0);
        if connect.is_null() {
            return Err("WinHttpConnect failed".into());
        }
        let _connect = WinHttpHandle(connect);

        let request = WinHttpOpenRequest(
            connect,
            &verb,
            &path,
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if request.is_null() {
            return Err("WinHttpOpenRequest failed".into());
        }
        let _request = WinHttpHandle(request);

        let _ = WinHttpAddRequestHeaders(request, &headers, WINHTTP_ADDREQ_FLAG_ADD);

        WinHttpSendRequest(request, None, None, 0, 0, 0)
            .map_err(|e| format!("network error: {}", e.message()))?;
        WinHttpReceiveResponse(request, std::ptr::null_mut())
            .map_err(|e| format!("response error: {}", e.message()))?;

        let mut status_code: u32 = 0;
        let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status_code as *mut u32 as *mut c_void),
            &mut status_len,
            std::ptr::null_mut(),
        )
        .map_err(|e| format!("status query failed: {}", e.message()))?;

        if status_code == 404 {
            return Err("no published releases yet".into());
        }
        if status_code != 200 {
            return Err(format!("GitHub returned HTTP {status_code}"));
        }

        let mut body = Vec::new();
        loop {
            let mut avail: u32 = 0;
            WinHttpQueryDataAvailable(request, &mut avail)
                .map_err(|e| format!("read error: {}", e.message()))?;
            if avail == 0 {
                break;
            }
            let mut chunk = vec![0u8; avail as usize];
            let mut read: u32 = 0;
            WinHttpReadData(request, chunk.as_mut_ptr() as *mut c_void, avail, &mut read)
                .map_err(|e| format!("read error: {}", e.message()))?;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read as usize]);
        }

        String::from_utf8(body).map_err(|e| format!("invalid UTF-8 response: {e}"))
    }
}

#[cfg(target_os = "macos")]
fn fetch_latest_release_json() -> Result<String, String> {
    use std::process::Command;

    let user_agent = format!("GainMixer/{}", env!("CARGO_PKG_VERSION"));
    let output = Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            "10",
            "-H",
            "Accept: application/vnd.github+json",
            "-A",
            &user_agent,
            "https://api.github.com/repos/pedrofgodinho/gain/releases/latest",
        ])
        .output()
        .map_err(|e| format!("failed to run curl: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("update check failed: {}", stderr.trim()));
    }

    String::from_utf8(output.stdout).map_err(|e| format!("invalid UTF-8 response: {e}"))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn fetch_latest_release_json() -> Result<String, String> {
    Err("update checks are not supported on this platform".into())
}

/// Opens `url` (or local directory path) in the user's default browser / file manager.
#[cfg(windows)]
pub fn open_releases_page(url: &str) {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows_core::{HSTRING, PCWSTR, w};

    let target = HSTRING::from(url);
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &target,
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

#[cfg(target_os = "macos")]
pub fn open_releases_page(url: &str) {
    let _ = std::process::Command::new("open").arg(url).spawn();
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn open_releases_page(_url: &str) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_v_prefixed_and_bare_semver_tags() {
        assert_eq!(
            compare_release_tag("1.0.0", "v1.1.0", Some("https://example.com/r".into())),
            UpdateCheckResult::Available {
                latest: "1.1.0".into(),
                url: "https://example.com/r".into(),
            }
        );
        assert_eq!(
            compare_release_tag("1.0.0", "1.0.1", None),
            UpdateCheckResult::Available {
                latest: "1.0.1".into(),
                url: RELEASES_PAGE_URL.into(),
            }
        );
        assert_eq!(
            compare_release_tag("1.0.0", "v1.0.0", None),
            UpdateCheckResult::UpToDate
        );
        assert_eq!(
            compare_release_tag("1.2.0", "v1.1.9", None),
            UpdateCheckResult::UpToDate
        );
        assert!(matches!(
            compare_release_tag("1.0.0", "not-a-version", None),
            UpdateCheckResult::Failed(_)
        ));
    }
}
