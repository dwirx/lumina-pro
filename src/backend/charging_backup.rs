use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};

use super::{Settings, Store, Totals};

const FORMAT: &str = "lumina.charging";
const VERSION: u32 = 1;
const MAX_BACKUP_BYTES: u64 = 8 * 1024 * 1024;

pub enum DataAction {
    Export(PathBuf),
    Import(PathBuf),
    Clear { reset_settings: bool },
}

#[derive(Deserialize, Serialize)]
struct Backup {
    format: String,
    version: u32,
    settings: Settings,
    days: Vec<Day>,
    session: Option<Session>,
}

#[derive(Deserialize, Serialize)]
struct Day {
    day: String,
    away: bool,
    kwh: f64,
    rupiah: f64,
    seconds: i64,
    idle_seconds: i64,
    peak_watts: f64,
}

#[derive(Deserialize, Serialize)]
struct Session {
    connected: bool,
    totals: Totals,
}

impl Store {
    pub(super) fn data_action(&mut self, action: DataAction) -> Result<String> {
        match action {
            DataAction::Export(path) => {
                let backup = self.backup()?;
                write_backup(&path, &backup)?;
                Ok(format!(
                    "Exported {} daily records to {}.",
                    backup.days.len(),
                    path.display()
                ))
            }
            DataAction::Import(path) => {
                let backup = read_backup(&path)?;
                self.restore(&backup)?;
                Ok(format!(
                    "Restored {} daily records and charging settings.",
                    backup.days.len()
                ))
            }
            DataAction::Clear { reset_settings } => {
                let tx = self
                    .0
                    .transaction_with_behavior(TransactionBehavior::Immediate)?;
                let count = clear(&tx)?;
                if reset_settings {
                    Self::write_settings(&tx, Settings::default(), false)?;
                    tx.execute(
                        "UPDATE charging_settings SET auto_idle_watts = NULL, auto_samples = 0 WHERE id = 1",
                        [],
                    )?;
                }
                tx.commit()?;
                Ok(format!(
                    "Cleared {count} daily records and the last session."
                ))
            }
        }
    }

    fn backup(&self) -> Result<Backup> {
        let tx = self.0.unchecked_transaction()?;
        let settings = self.settings()?;
        let (connected, totals) = self.session()?;
        let session = (connected || totals.seconds > 0).then_some(Session { connected, totals });
        let days = {
            let mut query = tx.prepare(
                "SELECT day, away, kwh, rupiah, usage.seconds, COALESCE(idle.seconds, 0), peak_watts
                 FROM charging_day AS usage LEFT JOIN charging_day_idle AS idle USING(day, away)
                 ORDER BY day, away",
            )?;
            let rows = query.query_map([], |row| {
                Ok(Day {
                    day: row.get(0)?,
                    away: row.get(1)?,
                    kwh: row.get(2)?,
                    rupiah: row.get(3)?,
                    seconds: row.get(4)?,
                    idle_seconds: row.get(5)?,
                    peak_watts: row.get(6)?,
                })
            })?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        tx.commit()?;
        Ok(Backup {
            format: FORMAT.into(),
            version: VERSION,
            settings,
            days,
            session,
        })
    }

    fn restore(&mut self, backup: &Backup) -> Result<()> {
        ensure!(
            backup.format == FORMAT && backup.version == VERSION,
            "This file is not a supported Lumina charging backup"
        );
        ensure!(
            backup.settings.valid(),
            "The backup contains invalid power or tariff settings"
        );
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        clear(&tx)?;
        Self::write_settings(&tx, backup.settings, false)?;
        {
            let mut date = tx.prepare("SELECT date(?1, '+0 days') IS ?1")?;
            let mut usage =
                tx.prepare("INSERT INTO charging_day VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?;
            let mut idle = tx.prepare("INSERT INTO charging_day_idle VALUES (?1, ?2, ?3)")?;
            for day in &backup.days {
                ensure!(
                    day.day.len() == 10
                        && date.query_row([&day.day], |row| row.get::<_, bool>(0))?
                        && (0..=172_800).contains(&day.seconds)
                        && (0..=day.seconds).contains(&day.idle_seconds)
                        && valid_reading(day.kwh, day.rupiah, day.peak_watts),
                    "Invalid daily record for {}",
                    day.day,
                );
                usage
                    .execute(params![
                        day.day,
                        day.away,
                        day.kwh,
                        day.rupiah,
                        day.seconds,
                        day.peak_watts
                    ])
                    .with_context(|| {
                        format!("Could not restore the daily record for {}", day.day)
                    })?;
                if day.idle_seconds > 0 {
                    idle.execute(params![day.day, day.away, day.idle_seconds])?;
                }
            }
        }
        if let Some(session) = &backup.session {
            let totals = session.totals;
            ensure!(
                totals.seconds <= 3_155_760_000
                    && totals.idle_seconds <= totals.seconds
                    && (0.0..=1_000_000.0).contains(&totals.home_kwh)
                    && (0.0..=1_000_000.0).contains(&totals.away_kwh)
                    && valid_reading(totals.kwh(), totals.rupiah, totals.peak_watts),
                "The backup contains an invalid AC session",
            );
            tx.execute(
                "INSERT INTO charging_session VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    session.connected,
                    totals.home_kwh,
                    totals.away_kwh,
                    totals.rupiah,
                    totals.seconds as i64,
                    totals.idle_seconds as i64,
                    totals.peak_watts
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

fn clear(db: &Connection) -> rusqlite::Result<usize> {
    let removed = db.execute("DELETE FROM charging_day", [])?;
    db.execute_batch(
        "DELETE FROM charging_day_idle;
         DELETE FROM charging_session;
         UPDATE charging_settings SET recorded_until = unixepoch() WHERE id = 1;",
    )?;
    Ok(removed)
}

fn valid_reading(kwh: f64, rupiah: f64, watts: f64) -> bool {
    (0.0..=1_000_000.0).contains(&kwh)
        && (0.0..=1_000_000_000_000.0).contains(&rupiah)
        && (0.0..=100_000.0).contains(&watts)
}

fn read_backup(path: &Path) -> Result<Backup> {
    let mut data = Vec::new();
    File::open(path)?
        .take(MAX_BACKUP_BYTES + 1)
        .read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= MAX_BACKUP_BYTES,
        "The charging backup exceeds 8 MB"
    );
    serde_json::from_slice(&data).context("Read the Lumina charging backup")
}

fn write_backup(path: &Path, backup: &Backup) -> Result<()> {
    ensure!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json")),
        "Choose a .json file for the charging backup",
    );
    let data = serde_json::to_vec_pretty(backup)?;
    ensure!(
        data.len() as u64 <= MAX_BACKUP_BYTES,
        "The charging backup exceeds 8 MB"
    );
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let temp = path.with_file_name(format!(
        ".lumina-charging-{}-{stamp}.tmp",
        std::process::id()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let written = file.write_all(&data).and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.context("Save the charging backup")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::charging::{PanelWindow, Sample};
    use std::time::Duration;

    #[test]
    fn session_and_positions_survive_reopen_and_backup_round_trip_is_atomic() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!(
            "lumina-charging-{}-{stamp}.sqlite3",
            std::process::id()
        ));
        let json_path = db_path.with_extension("json");
        let settings = Settings {
            home_rate: 1_352.0,
            ..Settings::default()
        };
        let session;
        let start = Sample {
            time: Duration::from_secs(60),
            utc: 1_796_143_200,
            watts: 24.0,
            charging: false,
            settings,
            meter_live: false,
        };
        let end = Sample {
            time: start.time + Duration::from_secs(5),
            utc: start.utc + 5,
            ..start
        };
        {
            let mut store = Store::initialize(Connection::open(&db_path).unwrap()).unwrap();
            store
                .0
                .execute_batch(
                    "CREATE TABLE unrelated (value INTEGER); INSERT INTO unrelated VALUES (7);",
                )
                .unwrap();
            store.save(settings).unwrap();
            store.mark_connected().unwrap();
            store.record(start, end).unwrap();
            store
                .save_position(PanelWindow::Tray, [-415.0, 61.0])
                .unwrap();
            store
                .save_position(PanelWindow::Floating, [208.0, 97.0])
                .unwrap();
            session = store.session().unwrap().1;
            assert_eq!(session.seconds, 5);
            store
                .data_action(DataAction::Export(json_path.clone()))
                .unwrap();
        }
        {
            let mut store = Store::open(db_path.clone()).unwrap();
            store.mark_connected().unwrap();
            assert_eq!(store.session().unwrap(), (true, session));
            assert_eq!(store.settings().unwrap(), settings);
            let positions = store.positions().unwrap();
            assert_eq!(positions.tray, Some([-415.0, 61.0]));
            assert_eq!(positions.floating, Some([208.0, 97.0]));

            let mut invalid = read_backup(&json_path).unwrap();
            invalid.days[0].idle_seconds += 1;
            assert!(store.restore(&invalid).is_err());
            assert_eq!(store.session().unwrap(), (true, session));
            assert_eq!(store.backup().unwrap().days.len(), 1);

            store
                .data_action(DataAction::Clear {
                    reset_settings: true,
                })
                .unwrap();
            assert_eq!(store.session().unwrap().1.seconds, 0);
            assert_eq!(store.settings().unwrap(), Settings::default());
            assert!(store.backup().unwrap().days.is_empty());
            store
                .data_action(DataAction::Import(json_path.clone()))
                .unwrap();
            assert_eq!(store.session().unwrap(), (true, session));
            assert_eq!(store.settings().unwrap(), settings);
            assert_eq!(store.positions().unwrap().tray, positions.tray);
            let untouched = store
                .0
                .query_row("SELECT value FROM unrelated", [], |row| {
                    row.get::<_, i32>(0)
                })
                .unwrap();
            assert_eq!(untouched, 7);
            store.mark_disconnected().unwrap();
            assert_eq!(store.session().unwrap(), (false, session));
            store.mark_connected().unwrap();
            assert_eq!(store.session().unwrap(), (true, Totals::default()));
        }
        fs::remove_file(json_path).unwrap();
        fs::remove_file(db_path).unwrap();
    }

    #[test]
    fn legacy_backup_without_auto_calibrate_deserializes_with_safe_default() {
        let legacy_json = r#"{
            "format": "lumina.charging",
            "version": 1,
            "settings": {
                "enabled": true,
                "away": false,
                "home_rate": 1444.7,
                "away_rate": 0.0,
                "use_meter": false,
                "meter_watts": 30.0,
                "idle_meter_watts": 0.0,
                "efficiency": 88.0,
                "system_watts": 15.0,
                "meter_address": null
            },
            "days": [],
            "session": null
        }"#;
        let backup: Backup = serde_json::from_str(legacy_json).unwrap();
        assert!(backup.settings.auto_calibrate);
        let mut store = Store::initialize(Connection::open_in_memory().unwrap()).unwrap();
        store.restore(&backup).unwrap();
        assert!(store.settings().unwrap().auto_calibrate);
        assert!((store.settings().unwrap().efficiency - 88.0).abs() < 1e-8);
    }
}
