//! WindUSB core for Android.
//!
//! Everything that does the work lives here, in Rust: the USB mass storage
//! driver (no root needed), hybrid MBR/UEFI partitioning, FAT32 formatting/writing, the
//! UDF/ISO9660 reader, WIM splitting and the translations. The Kotlin app
//! is only the Material 3 UI and the Android plumbing (USB permission, file
//! picker, foreground service) around the JNI calls in `jni_api`.

pub mod block;
pub mod dd;
pub mod donate;
pub mod fat32;
pub mod flash;
pub mod iso;
pub mod partition;
pub mod unattend;
pub mod usb;
pub mod util;
pub mod wimsplit;

/// The desktop app's translation code, shared as-is with the same po/ files.
#[path = "../../../src/i18n.rs"]
pub mod i18n;

#[cfg(target_os = "android")]
mod jni_api;

/// Log a line: logcat on Android, stderr elsewhere.
pub fn log(tag: &str, msg: &str) {
    #[cfg(target_os = "android")]
    {
        use std::ffi::CString;
        #[link(name = "log")]
        extern "C" {
            fn __android_log_write(
                prio: i32,
                tag: *const std::ffi::c_char,
                text: *const std::ffi::c_char,
            ) -> i32;
        }
        let t = CString::new(format!("windusb-{}", tag)).unwrap_or_default();
        let m = CString::new(msg.replace('\0', " ")).unwrap_or_default();
        unsafe {
            __android_log_write(4, t.as_ptr(), m.as_ptr()); // ANDROID_LOG_INFO
        }
        jni_api::forward_log_to_app(tag, msg);
    }
    #[cfg(not(target_os = "android"))]
    eprintln!("[{}] {}", tag, msg);
}

/// Pick the first supported language from Android's locale list. Russian is
/// the required fallback when neither Russian nor Ukrainian is configured.
/// Must run before the first translated string.
pub fn set_language(tags: &str) {
    let selected = tags
        .split(',')
        .filter_map(|tag| {
            let language = tag
                .split(['-', '_'])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            matches!(language.as_str(), "ru" | "uk").then_some(language)
        })
        .next()
        .unwrap_or_else(|| "ru".to_string());
    std::env::set_var("LANGUAGE", selected);
}

#[cfg(test)]
mod tests {
    #[test]
    fn android_locale_tags_pick_russian_or_ukrainian_then_fallback_to_russian() {
        super::set_language("en-US,uk-UA,ru-RU");
        assert_eq!(std::env::var("LANGUAGE").unwrap(), "uk");
        super::set_language("ru-RU,en-US");
        assert_eq!(std::env::var("LANGUAGE").unwrap(), "ru");
        super::set_language("en-US,fr-FR");
        assert_eq!(std::env::var("LANGUAGE").unwrap(), "ru");
    }
}
