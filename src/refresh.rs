use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

use crate::store::{store_path, write_private_atomically};

const MAX_MINUTES: u64 = 1440;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RefreshSettings {
    pub enabled: bool,
    pub interval_minutes: u64,
}

impl Default for RefreshSettings {
    fn default() -> Self {
        Self { enabled: true, interval_minutes: 1 }
    }
}

impl RefreshSettings {
    pub fn normalized(mut self) -> Self {
        self.interval_minutes = self.interval_minutes.clamp(1, MAX_MINUTES);
        self
    }

    pub fn adjusted(self, delta: i64) -> Self {
        Self {
            interval_minutes: self.interval_minutes.saturating_add_signed(delta),
            ..self
        }.normalized()
    }

    pub fn load() -> Self {
        store_path().ok()
            .map(|path| path.with_file_name("refresh-settings.json"))
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
            .unwrap_or_default().normalized()
    }

    pub fn save(self) -> Result<(), String> {
        let path = store_path()?.with_file_name("refresh-settings.json");
        let bytes = serde_json::to_vec_pretty(&self.normalized()).map_err(|err| err.to_string())?;
        write_private_atomically(&path, &bytes)
    }
}

pub struct RefreshSchedule {
    pub settings: RefreshSettings,
    next_due: Option<Instant>,
}

impl RefreshSchedule {
    pub fn new(settings: RefreshSettings, now: Instant) -> Self {
        let mut schedule = Self { settings: settings.normalized(), next_due: None };
        schedule.restart(now);
        schedule
    }

    pub fn restart(&mut self, now: Instant) {
        self.next_due = self.settings.enabled.then(|| now + Duration::from_secs(self.settings.interval_minutes * 60));
    }

    pub fn configure(&mut self, settings: RefreshSettings, now: Instant) {
        self.settings = settings.normalized();
        self.restart(now);
    }

    pub fn take_due(&mut self, now: Instant) -> bool {
        if self.next_due.is_some_and(|due| now >= due) {
            self.restart(now);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_and_change_interval_cancel_old_deadlines() {
        let now = Instant::now();
        let mut schedule = RefreshSchedule::new(RefreshSettings::default(), now);
        assert!(!schedule.take_due(now + Duration::from_secs(59)));
        assert!(schedule.take_due(now + Duration::from_secs(60)));
        schedule.configure(RefreshSettings { enabled: false, interval_minutes: 1 }, now + Duration::from_secs(61));
        assert!(!schedule.take_due(now + Duration::from_secs(600)));
        schedule.configure(RefreshSettings { enabled: true, interval_minutes: 5 }, now + Duration::from_secs(600));
        assert!(!schedule.take_due(now + Duration::from_secs(899)));
        assert!(schedule.take_due(now + Duration::from_secs(900)));
        assert!(!schedule.take_due(now + Duration::from_secs(900)));
    }

    #[test]
    fn legacy_defaults_and_bounds() {
        let settings: RefreshSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings, RefreshSettings::default());
        assert_eq!(settings.adjusted(-10).interval_minutes, 1);
        assert_eq!(settings.adjusted(10000).interval_minutes, MAX_MINUTES);
        let paused = RefreshSettings { enabled: false, interval_minutes: 17 };
        assert_eq!(serde_json::from_str::<RefreshSettings>(&serde_json::to_string(&paused).unwrap()).unwrap(), paused);
    }
}
