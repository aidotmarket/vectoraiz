//! System regional date/clock preferences, independent of the WebView language.
use chrono::{DateTime, Local};

pub fn format_local(time: &str, locale: Option<&str>) -> String {
    let Ok(time) = DateTime::parse_from_rfc3339(time) else {
        return String::new();
    };
    let local = time.with_timezone(&Local);
    platform(&local, locale).unwrap_or_else(|| local.format("%Y-%m-%d %H:%M").to_string())
}

#[cfg(not(target_os = "macos"))]
fn platform(_: &DateTime<Local>, _: Option<&str>) -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
mod cf_owned {
    use core_foundation_sys::base::{CFRelease, CFTypeRef};

    // Own every Create/Copy result, including early-return paths.
    pub(super) struct Owned(pub CFTypeRef);
    impl Drop for Owned {
        fn drop(&mut self) {
            unsafe { CFRelease(self.0) }
        }
    }
    pub(super) fn own(pointer: CFTypeRef) -> Option<Owned> {
        (!pointer.is_null()).then(|| Owned(pointer))
    }

    #[test]
    fn null_returns_none_without_releasing() {
        // CFRelease(NULL) is invalid: a null result must never create an owner.
        assert!(own(std::ptr::null()).is_none());
    }
}

#[cfg(target_os = "macos")]
fn platform(time: &DateTime<Local>, locale: Option<&str>) -> Option<String> {
    use cf_owned::own;
    use core_foundation_sys::{date_formatter::*, locale::*, string::*};
    unsafe {
        let locale = if let Some(name) = locale {
            let name = std::ffi::CString::new(name).ok()?;
            let id = own(CFStringCreateWithCString(
                std::ptr::null(),
                name.as_ptr(),
                kCFStringEncodingUTF8,
            )
            .cast())?;
            own(CFLocaleCreate(std::ptr::null(), id.0.cast()).cast())?
        } else {
            own(CFLocaleCopyCurrent().cast())?
        };
        let formatter = own(CFDateFormatterCreate(
            std::ptr::null(),
            locale.0.cast(),
            kCFDateFormatterShortStyle,
            kCFDateFormatterShortStyle,
        )
        .cast())?;
        // CF accepts an absolute instant (epoch 2001-01-01) and converts it to
        // its default local timezone. Do not apply the local offset twice.
        let absolute = time.timestamp_millis() as f64 / 1000.0 - 978_307_200.0;
        let text = own(CFDateFormatterCreateStringWithAbsoluteTime(
            std::ptr::null(),
            formatter.0.cast_mut().cast(),
            absolute,
        )
        .cast())?;
        let length = CFStringGetMaximumSizeForEncoding(
            CFStringGetLength(text.0.cast()),
            kCFStringEncodingUTF8,
        ) + 1;
        let mut buffer = vec![0u8; length as usize];
        if CFStringGetCString(
            text.0.cast(),
            buffer.as_mut_ptr().cast(),
            length,
            kCFStringEncodingUTF8,
        ) == 0
        {
            return None;
        }
        Some(
            std::ffi::CStr::from_ptr(buffer.as_ptr().cast())
                .to_string_lossy()
                .into_owned(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    #[test]
    fn date_order_hour_cycle_and_no_seconds() {
        let time = Local
            .with_ymd_and_hms(2026, 11, 4, 15, 4, 37)
            .single()
            .unwrap()
            .to_rfc3339();
        for locale in ["en-US", "en-GB"] {
            let text = format_local(&time, Some(locale));
            #[cfg(target_os = "macos")]
            {
                let numbers: Vec<_> = text
                    .split(|c: char| !c.is_ascii_digit())
                    .filter(|s| !s.is_empty())
                    .collect();
                let (first, second) = if locale == "en-US" { (11, 4) } else { (4, 11) };
                assert_eq!(numbers[0].parse::<u32>().unwrap(), first, "{text}");
                assert_eq!(numbers[1].parse::<u32>().unwrap(), second, "{text}");
                if locale == "en-US" {
                    assert!(
                        text.contains("3:04") && text.to_uppercase().contains("PM"),
                        "{text}"
                    );
                    assert!(!text.contains("15:04"), "{text}");
                } else {
                    assert!(text.contains("15:04"), "{text}");
                    assert!(!text.to_uppercase().contains("PM"), "{text}");
                }
                assert!(!text.contains(":37"), "{text}");
                assert_eq!(text.matches(':').count(), 1, "{text}");
            }
            #[cfg(not(target_os = "macos"))]
            assert_eq!(text, "2026-11-04 15:04");
        }
        assert_eq!(format_local("invalid", None), "");
    }
}
