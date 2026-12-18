//! The tray's saved settings, kept per user in `%LOCALAPPDATA%\HowlPC\settings.json`.

use crate::jobs::JobLimits;
use serde::{Deserialize, Serialize};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

/// What the tray remembers between runs. A missing field reads as its default, so a
/// file written by an older Howl still loads.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The hands-free microphone is available to a tap of the shortcut.
    pub hands_free: bool,
    /// How many steps and minutes a Howl Jr job may take before it stops on its own.
    pub job_limits: JobLimits,
}

impl Settings {
    /// The saved settings, or the defaults on a fresh install or an unreadable file.
    pub fn load() -> Self {
        Self::path().map_or_else(Self::default, |path| Self::load_at(&path))
    }

    pub fn load_at(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Saves the settings. A failure keeps the previous file and leaves the setting in
    /// force for this run, which is not worth interrupting the user over.
    pub fn save(&self) {
        if let Some(path) = Self::path() {
            let _ = self.save_at(&path);
        }
    }

    pub fn save_at(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        fs::write(path, text)
    }

    pub fn path() -> Option<PathBuf> {
        env::var_os("LOCALAPPDATA").map(|root| {
            PathBuf::from(root)
                .join(howlpc::migrate::DATA_DIR)
                .join("settings.json")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    /// A path under the temp folder that no test shares.
    fn scratch() -> PathBuf {
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        env::temp_dir().join(format!(
            "howl-settings-{}-{unique}.json",
            std::process::id()
        ))
    }

    #[test]
    fn hands_free_mic_is_off_on_a_fresh_install() {
        let fresh = scratch();
        assert_eq!(Settings::load_at(&fresh), Settings::default());
        assert!(!Settings::load_at(&fresh).hands_free);
    }

    #[test]
    fn hands_free_mic_is_remembered() {
        let path = scratch();
        let settings = Settings {
            hands_free: true,
            ..Settings::default()
        };
        settings.save_at(&path).unwrap();
        assert_eq!(Settings::load_at(&path), settings);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn job_limits_have_defaults_and_are_remembered_and_brought_into_range() {
        let older = scratch();
        fs::write(&older, r#"{"hands_free":true}"#).unwrap();
        assert_eq!(Settings::load_at(&older).job_limits, JobLimits::default());
        fs::remove_file(&older).unwrap();

        let cases: &[(&str, JobLimits, JobLimits)] = &[
            (
                "saved limits",
                JobLimits {
                    steps: 12,
                    minutes: 3,
                },
                JobLimits {
                    steps: 12,
                    minutes: 3,
                },
            ),
            (
                "zero never lifts a limit",
                JobLimits {
                    steps: 0,
                    minutes: 0,
                },
                JobLimits {
                    steps: 1,
                    minutes: 1,
                },
            ),
            (
                "too high",
                JobLimits {
                    steps: u32::MAX,
                    minutes: u32::MAX,
                },
                JobLimits {
                    steps: 200,
                    minutes: 120,
                },
            ),
        ];
        for (case, saved, used) in cases {
            let path = scratch();
            let settings = Settings {
                job_limits: *saved,
                ..Settings::default()
            };
            settings.save_at(&path).unwrap();
            let loaded = Settings::load_at(&path);
            assert_eq!(loaded.job_limits, *saved, "{case}: kept as written");
            assert_eq!(loaded.job_limits.bounded(), *used, "{case}");
            fs::remove_file(&path).unwrap();
        }
        let partial = scratch();
        fs::write(&partial, r#"{"job_limits":{"steps":5}}"#).unwrap();
        assert_eq!(
            Settings::load_at(&partial).job_limits,
            JobLimits {
                steps: 5,
                minutes: JobLimits::default().minutes
            }
        );
        fs::remove_file(&partial).unwrap();
    }

    #[test]
    fn an_unreadable_file_reads_as_the_defaults() {
        let path = scratch();
        fs::write(&path, "not json").unwrap();
        assert_eq!(Settings::load_at(&path), Settings::default());
        fs::remove_file(&path).unwrap();
    }
}
