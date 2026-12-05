//! UI text selected by the system language; Chinese and English are
//! currently supported.
//!
//! Language detection follows the POSIX locale convention:
//! `LC_ALL` → `LC_MESSAGES` → `LANG`. A primary language subtag of `zh`
//! selects Chinese; anything else (including `C`, empty or unknown values)
//! selects English. Only user-facing UI text (the tray menu) is covered;
//! errors and logs stay in English so they can be searched verbatim in
//! issues.

use std::env;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Zh,
    En,
}

/// Detect the current language in convention order; with no locale variable
/// at all, English is used.
pub fn current() -> Lang {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Some(value) = env::var_os(var) {
            let value = value.to_string_lossy();
            if !value.trim().is_empty() {
                return from_locale(&value);
            }
        }
    }
    Lang::En
}

/// Primary language subtag of a locale: `zh_CN.UTF-8` → `zh`.
fn language_component(locale: &str) -> &str {
    locale.split(['_', '-', '.', '@']).next().unwrap_or(locale)
}

fn from_locale(locale: &str) -> Lang {
    match language_component(&locale.trim().to_ascii_lowercase()) {
        "zh" => Lang::Zh,
        _ => Lang::En,
    }
}

/// All tray and menu text. Every new user-visible string must be added in
/// both languages.
pub struct Text {
    lang: Lang,
}

impl Text {
    pub fn from_system() -> Self {
        Self { lang: current() }
    }

    pub fn app_title(&self, running: bool) -> String {
        match self.lang {
            Lang::Zh => {
                if running {
                    "Cutefish RDP 服务（运行中）".to_string()
                } else {
                    "Cutefish RDP 服务（已停止）".to_string()
                }
            }
            Lang::En => {
                if running {
                    "Cutefish RDP Server (running)".to_string()
                } else {
                    "Cutefish RDP Server (stopped)".to_string()
                }
            }
        }
    }

    pub fn start_service(&self) -> String {
        match self.lang {
            Lang::Zh => "启动服务".to_string(),
            Lang::En => "Start service".to_string(),
        }
    }

    pub fn stop_service(&self) -> String {
        match self.lang {
            Lang::Zh => "停止服务".to_string(),
            Lang::En => "Stop service".to_string(),
        }
    }

    pub fn exit(&self) -> String {
        match self.lang {
            Lang::Zh => "退出".to_string(),
            Lang::En => "Exit".to_string(),
        }
    }

    pub fn displays(&self) -> String {
        match self.lang {
            Lang::Zh => "显示器".to_string(),
            Lang::En => "Displays".to_string(),
        }
    }

    pub fn about(&self) -> String {
        match self.lang {
            Lang::Zh => "关于".to_string(),
            Lang::En => "About".to_string(),
        }
    }

    pub fn about_version(&self, version: &str) -> String {
        match self.lang {
            Lang::Zh => format!("Cutefish RDP 服务 {version}"),
            Lang::En => format!("Cutefish RDP Server {version}"),
        }
    }

    pub fn about_description(&self) -> String {
        match self.lang {
            Lang::Zh => "共享当前 Cutefish 桌面".to_string(),
            Lang::En => "Share the current Cutefish desktop".to_string(),
        }
    }

    pub fn allow_connection(&self, label: &str) -> String {
        match self.lang {
            Lang::Zh => format!("允许连接（{label}）"),
            Lang::En => format!("Allow connection ({label})"),
        }
    }

    pub fn deny_connection(&self, label: &str) -> String {
        match self.lang {
            Lang::Zh => format!("拒绝连接（{label}）"),
            Lang::En => format!("Deny connection ({label})"),
        }
    }

    pub fn connection_approval(&self) -> String {
        match self.lang {
            Lang::Zh => "连接确认".to_string(),
            Lang::En => "Connection approval".to_string(),
        }
    }

    pub fn confirm_ask(&self) -> String {
        match self.lang {
            Lang::Zh => "每次确认".to_string(),
            Lang::En => "Ask every time".to_string(),
        }
    }

    pub fn confirm_auto(&self) -> String {
        match self.lang {
            Lang::Zh => "自动允许".to_string(),
            Lang::En => "Allow automatically".to_string(),
        }
    }

    pub fn notify_title(&self) -> String {
        match self.lang {
            Lang::Zh => "远程桌面连接请求".to_string(),
            Lang::En => "Remote desktop connection request".to_string(),
        }
    }

    pub fn notify_body(&self, label: &str) -> String {
        match self.lang {
            Lang::Zh => format!("来自 {label} 的连接正在等待确认"),
            Lang::En => format!("A connection from {label} is waiting for approval"),
        }
    }

    pub fn notify_allow(&self) -> String {
        match self.lang {
            Lang::Zh => "允许".to_string(),
            Lang::En => "Allow".to_string(),
        }
    }

    pub fn notify_deny(&self) -> String {
        match self.lang {
            Lang::Zh => "拒绝".to_string(),
            Lang::En => "Deny".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_language_is_parsed_by_prefix() {
        assert_eq!(from_locale("zh_CN.UTF-8"), Lang::Zh);
        assert_eq!(from_locale("zh_TW"), Lang::Zh);
        assert_eq!(from_locale("zh_Hans"), Lang::Zh);
        assert_eq!(from_locale("ZH_cn.utf8"), Lang::Zh);
        assert_eq!(from_locale("en_US.UTF-8"), Lang::En);
        assert_eq!(from_locale("C"), Lang::En);
        assert_eq!(from_locale("C.UTF-8"), Lang::En);
        assert_eq!(from_locale(""), Lang::En);
        assert_eq!(
            from_locale("zhu"),
            Lang::En,
            "a full language code other than zh is not Chinese"
        );
    }

    #[test]
    fn language_component_splits_on_locale_separators() {
        assert_eq!(language_component("zh_CN.UTF-8"), "zh");
        assert_eq!(language_component("en-US"), "en");
        assert_eq!(language_component("zh"), "zh");
    }
}
