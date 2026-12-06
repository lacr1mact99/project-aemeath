//! Proxy hệ thống WinINET (research R-6): dùng khi không có biến môi trường proxy.
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW};
use windows::core::{HSTRING, PCWSTR};

const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemProxy {
    pub enabled: bool,
    pub server: String,
    pub bypass: String,
}

impl SystemProxy {
    pub fn read() -> SystemProxy {
        SystemProxy {
            enabled: read_dword("ProxyEnable").unwrap_or(0) != 0,
            server: read_string("ProxyServer").unwrap_or_default(),
            bypass: read_string("ProxyOverride").unwrap_or_default(),
        }
    }

    /// URL proxy (`http://host:port`) cho `host`, hoặc `None` khi tắt, rỗng, hoặc `host` nằm trong danh sách bỏ qua.
    pub fn for_host(&self, host: &str) -> Option<String> {
        if !self.enabled || is_loopback(host) || self.bypassed(host) {
            return None;
        }
        let server = self.server.trim();
        let entry = if server.contains('=') {
            let pick = |scheme: &str| {
                server
                    .split(';')
                    .find_map(|e| e.trim().strip_prefix(scheme).and_then(|v| v.strip_prefix('=')).map(str::trim))
            };
            pick("https").or_else(|| pick("http"))?
        } else {
            server
        };
        let entry = entry.trim_start_matches("http://");
        (!entry.is_empty()).then(|| format!("http://{entry}"))
    }

    fn bypassed(&self, host: &str) -> bool {
        self.bypass.split([';', ' ']).map(str::trim).filter(|p| !p.is_empty()).any(|p| {
            if p.eq_ignore_ascii_case("<local>") {
                !host.contains('.')
            } else {
                glob(&p.to_ascii_lowercase(), &host.to_ascii_lowercase())
            }
        })
    }
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn glob(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if parts.len() == 1 {
        return pattern == text;
    }
    if !text.starts_with(first) || text.len() < first.len() + last.len() || !text.ends_with(last) {
        return false;
    }
    let mut rest = &text[first.len()..text.len() - last.len()];
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(i) => rest = &rest[i + mid.len()..],
            None => return false,
        }
    }
    true
}

fn read_dword(name: &str) -> Option<u32> {
    let (key, value_name) = (HSTRING::from(KEY), HSTRING::from(name));
    let mut value = 0u32;
    let mut size = 4u32;
    // SAFETY: bộ đệm là biến cục bộ 4 byte, `size` khớp.
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(value_name.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
    };
    r.is_ok().then_some(value)
}

fn read_string(name: &str) -> Option<String> {
    let (key, value) = (HSTRING::from(KEY), HSTRING::from(name));
    let mut size = 0u32;
    // SAFETY: lần gọi đầu chỉ hỏi kích thước (không có bộ đệm).
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    }
    .ok()
    .ok()?;
    let mut buf = vec![0u16; (size as usize).div_ceil(2)];
    // SAFETY: `buf` có đúng `size` byte như RegGetValueW vừa báo.
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    }
    .ok()
    .ok()?;
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(server: &str, bypass: &str) -> SystemProxy {
        SystemProxy { enabled: true, server: server.into(), bypass: bypass.into() }
    }

    #[test]
    fn picks_server_and_honours_bypass() {
        assert_eq!(p("proxy.corp:8080", "").for_host("llm.example.com").as_deref(), Some("http://proxy.corp:8080"));
        assert_eq!(p("http=h:1;https=s:2;socks=x:3", "").for_host("a.b").as_deref(), Some("http://s:2"));
        assert_eq!(p("http=h:1", "").for_host("a.b").as_deref(), Some("http://h:1"));
        assert_eq!(p("socks=x:3", "").for_host("a.b"), None);
        assert_eq!(p("proxy:8080", "*.corp.local;10.*;<local>").for_host("llm.corp.local"), None);
        assert_eq!(p("proxy:8080", "*.corp.local;10.*;<local>").for_host("10.1.2.3"), None);
        assert_eq!(p("proxy:8080", "<local>").for_host("llmserver"), None);
        assert_eq!(p("proxy:8080", "LLM.Corp").for_host("llm.corp"), None);
        assert!(p("proxy:8080", "*.corp.local").for_host("corp.local.evil.com").is_some());
        assert_eq!(p("proxy:8080", "").for_host("127.0.0.1"), None);
        assert_eq!(p("proxy:8080", "").for_host("[::1]"), None);
        assert_eq!(SystemProxy { enabled: false, ..p("proxy:8080", "") }.for_host("a.b"), None);
        assert_eq!(p("", "").for_host("a.b"), None);
    }

    #[test]
    fn reading_the_registry_does_not_fail() {
        _ = SystemProxy::read();
    }
}
