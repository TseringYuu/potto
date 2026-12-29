//! The proxy configured in the system settings, for curl, which does not look there itself.

use url::Url;

/// A `--proxy` value for `url`, or `None` to connect directly. Automatic configuration scripts are
/// not evaluated, just as in `potto dev`.
#[cfg(target_os = "macos")]
pub(super) fn for_url(url: &Url) -> Option<String> {
    use objc2::rc::{autoreleasepool, Retained};
    use objc2::{msg_send, runtime::AnyObject};
    use objc2_foundation::{NSArray, NSDictionary, NSString, NSURL};

    type Entry = NSDictionary<NSString, AnyObject>;

    #[link(name = "CFNetwork", kind = "framework")]
    extern "C" {
        fn CFNetworkCopySystemProxySettings() -> *mut Entry;
        fn CFNetworkCopyProxiesForURL(url: &NSURL, settings: &Entry) -> *mut NSArray<Entry>;
        static kCFProxyTypeKey: &'static NSString;
        static kCFProxyHostNameKey: &'static NSString;
        static kCFProxyPortNumberKey: &'static NSString;
        static kCFProxyTypeHTTP: &'static NSString;
        static kCFProxyTypeHTTPS: &'static NSString;
        static kCFProxyTypeSOCKS: &'static NSString;
    }

    autoreleasepool(|_| {
        let target = NSURL::URLWithString(&NSString::from_str(url.as_str()))?;
        // Both calls hand over ownership, and CF collections double as their NS counterparts.
        let entries = unsafe {
            let settings = Retained::from_raw(CFNetworkCopySystemProxySettings())?;
            Retained::from_raw(CFNetworkCopyProxiesForURL(&target, &settings))?
        };
        // In order of preference; the exception list was already applied.
        let first = entries.firstObject()?;
        let text = |key: &NSString| {
            let value = first.objectForKey(key)?.downcast::<NSString>().ok()?;
            Some(value.to_string())
        };
        let (kind, host) = unsafe { (text(kCFProxyTypeKey)?, text(kCFProxyHostNameKey)?) };
        let port = unsafe { first.objectForKey(kCFProxyPortNumberKey)? };
        let port: isize = unsafe { msg_send![&*port, integerValue] };
        let scheme = unsafe {
            if kind == kCFProxyTypeSOCKS.to_string() {
                "socks5h"
            } else if kind == kCFProxyTypeHTTP.to_string() || kind == kCFProxyTypeHTTPS.to_string()
            {
                "http"
            } else {
                return None;
            }
        };
        Some(format!("{scheme}://{host}:{port}"))
    })
}

#[cfg(target_os = "windows")]
pub(super) fn for_url(url: &Url) -> Option<String> {
    use windows::Win32::Foundation::{GlobalFree, HGLOBAL};
    use windows::Win32::Networking::WinHttp::{
        WinHttpGetIEProxyConfigForCurrentUser, WINHTTP_CURRENT_USER_IE_PROXY_CONFIG,
    };
    use windows_core::PWSTR;

    let take = |text: PWSTR| {
        if text.is_null() {
            return None;
        }
        unsafe {
            let copy = text.to_string().ok();
            let _ = GlobalFree(Some(HGLOBAL(text.0.cast())));
            copy
        }
    };
    let mut config = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
    unsafe { WinHttpGetIEProxyConfigForCurrentUser(&mut config) }.ok()?;
    let servers = take(config.lpszProxy);
    let bypass = take(config.lpszProxyBypass);
    take(config.lpszAutoConfigUrl);
    from_internet_options(url, &servers?, bypass.as_deref().unwrap_or_default())
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub(super) fn for_url(_url: &Url) -> Option<String> {
    None
}

/// Reads the two strings behind Windows' proxy settings: `proxy:8080` or `http=a:80;https=b:81`,
/// and a bypass list such as `<local>;*.corp;10.*`.
#[cfg(any(target_os = "windows", test))]
fn from_internet_options(url: &Url, servers: &str, bypass: &str) -> Option<String> {
    fn entries(list: &str) -> impl Iterator<Item = &str> {
        list.split([';', ' ']).filter(|entry| !entry.is_empty())
    }

    let host = url.host_str()?;
    let any_case = glob::MatchOptions {
        case_sensitive: false,
        ..Default::default()
    };
    let bypassed = entries(bypass).any(|rule| {
        if rule.eq_ignore_ascii_case("<local>") {
            return !host.contains('.');
        }
        let rule = rule.split_once("://").map_or(rule, |(_, rest)| rest);
        glob::Pattern::new(rule).is_ok_and(|pattern| pattern.matches_with(host, any_case))
    });
    if bypassed {
        return None;
    }

    let mut fallback = None;
    for entry in entries(servers) {
        match entry.split_once('=') {
            Some((scheme, server)) if scheme.eq_ignore_ascii_case(url.scheme()) => {
                return Some(with_scheme(server, "http"));
            }
            Some((scheme, server)) if scheme.eq_ignore_ascii_case("socks") => {
                fallback.get_or_insert_with(|| with_scheme(server, "socks5h"));
            }
            Some(_) => {}
            None => return Some(with_scheme(entry, "http")),
        }
    }
    fallback
}

#[cfg(any(target_os = "windows", test))]
fn with_scheme(server: &str, scheme: &str) -> String {
    if server.contains("://") {
        server.to_string()
    } else {
        format!("{scheme}://{server}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_windows_proxy_settings() {
        let pick = |url: &str, servers: &str, bypass: &str| {
            from_internet_options(&Url::parse(url).unwrap(), servers, bypass)
        };
        let per_scheme = "http=a:80;https=b:81;socks=c:1080";
        assert_eq!(
            pick("https://x.dev/", per_scheme, "").as_deref(),
            Some("http://b:81")
        );
        assert_eq!(
            pick("https://x.dev/", "http=a:80;socks=c:1080", "").as_deref(),
            Some("socks5h://c:1080")
        );
        assert_eq!(pick("https://x.dev/", "http=a:80", ""), None);
        assert_eq!(
            pick("http://x.dev/", "proxy.corp:8080", "<local>;*.corp").as_deref(),
            Some("http://proxy.corp:8080")
        );
        assert_eq!(pick("http://wiki/", "p:1", "<local>;*.corp"), None);
        assert_eq!(pick("http://Git.Corp/", "p:1", "<local>;*.corp"), None);
        assert_eq!(pick("http://10.1.2.3/", "p:1", "10.*"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn asks_the_system_without_crashing() {
        if let Some(proxy) = for_url(&Url::parse("https://example.com/").unwrap()) {
            assert!(Url::parse(&proxy).unwrap().port().is_some(), "{proxy}");
        }
    }
}
