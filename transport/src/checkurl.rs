// Copyright 2026 AsahiArt
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Tailscale SSH check-mode URLs that are safe to hand to the system browser.
//!
//! The server fetches `HoldAndDelegate` itself. The URL the person can open
//! is in `action.Message`, sent as an SSH auth banner before auth completes
//! (`ssh/tailssh/tailssh.go`, `clientAuth`). It is not session stderr.
//! A keyboard-interactive instruction is accepted only if a server offers
//! that method; current tailscaled does not. Only
//! `https://login.tailscale.com/a/...` and `/admin/...` are forwarded.
//! Anything else stays on the SSH session and is not opened.

const PREFIX: &str = "https://login.tailscale.com";
const MAX_URL_LEN: usize = 200;
const MAX_SCAN: usize = 4096;
const MAX_URLS: usize = 4;

pub(crate) fn safe_check_urls(text: &str) -> Vec<String> {
    let text = if text.len() > MAX_SCAN {
        &text[..MAX_SCAN]
    } else {
        text
    };
    let mut found = Vec::new();
    let mut index = 0;
    while index < text.len() {
        let Some(relative) = text[index..].find(PREFIX) else {
            break;
        };
        let start = index + relative;
        let after = start + PREFIX.len();
        if !boundary_ok(text, start) {
            index = after;
            continue;
        }
        if !text[after..].starts_with('/') {
            index = start + PREFIX.len();
            continue;
        }
        let rest = &text[after..];
        let end = rest
            .char_indices()
            .find(|(_, ch)| !is_url_char(*ch))
            .map(|(at, _)| at)
            .unwrap_or(rest.len());
        let path = &rest[..end];
        if is_safe_path(path) {
            let url = format!("{PREFIX}{path}");
            if url.len() <= MAX_URL_LEN && !found.iter().any(|seen| seen == &url) {
                found.push(url);
                if found.len() == MAX_URLS {
                    break;
                }
            }
        }
        index = after.max(start + 1);
    }
    found
}

fn boundary_ok(text: &str, start: usize) -> bool {
    let Some(prev) = text[..start].chars().next_back() else {
        return true;
    };
    !prev.is_ascii_alphanumeric() && !matches!(prev, '.' | '@' | '-' | '_')
}

fn is_url_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '/' | '?' | '&' | '=' | '-' | '_' | '.' | '~')
}

fn is_safe_path(path: &str) -> bool {
    if path.contains('%') || path.contains('\\') || path.contains('@') || path.contains(':') {
        return false;
    }
    if path
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return false;
    }
    let tail = if let Some(rest) = path.strip_prefix("/a/") {
        rest
    } else if let Some(rest) = path.strip_prefix("/admin/") {
        rest
    } else {
        return false;
    };
    let body = tail.split('?').next().unwrap_or("");
    !body.is_empty() && !body.starts_with('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwards_only_login_tailscale_check_urls() {
        let banner = "\
Tailscale SSH requires an additional check.
To authenticate, visit: https://login.tailscale.com/a/abcDEF123
also https://login.tailscale.com/admin/machines/node-1?from=ssh
";
        assert_eq!(
            safe_check_urls(banner),
            vec![
                "https://login.tailscale.com/a/abcDEF123".to_string(),
                "https://login.tailscale.com/admin/machines/node-1?from=ssh".to_string(),
            ]
        );
    }

    #[test]
    fn rejects_lookalikes_and_non_https() {
        let samples = [
            "http://login.tailscale.com/a/abc",
            "https://login.tailscale.com.evil.com/a/abc",
            "https://evil.com/a/abc",
            "https://user:s3cret@login.tailscale.com/a/abc",
            "https://login.tailscale.com:443/a/abc",
            "https://login.tailscale.com/a/../../evil",
            "https://login.tailscale.com/a/",
            "https://LOGIN.tailscale.com/a/abc",
            "https://login.tailscale.com/other/abc",
        ];
        for sample in samples {
            assert_eq!(safe_check_urls(sample), Vec::<String>::new(), "{sample}");
        }
        // A backslash ends the token. The forwarded URL does not include it.
        assert_eq!(
            safe_check_urls("https://login.tailscale.com/a/abc\\evil"),
            vec!["https://login.tailscale.com/a/abc".to_string()]
        );
        // Percent-encoding ends the token. The forwarded URL stays on the
        // allowlisted host and does not include the encoded bytes.
        assert_eq!(
            safe_check_urls("https://login.tailscale.com/a/abc%2e%2e"),
            vec!["https://login.tailscale.com/a/abc".to_string()]
        );
    }
}
