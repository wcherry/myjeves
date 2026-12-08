use chrono::{Datelike, Timelike};
use serde_json::json;

use super::*;

/// Sunrise always at the given UTC time "tomorrow" relative to now.
struct FixedSun(DateTime<Utc>);

#[async_trait]
impl SunTimes for FixedSun {
    async fn next_event(&self, _event: SunEvent) -> Result<DateTime<Utc>> {
        Ok(self.0)
    }
}

fn utc(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

#[test]
fn parses_tool_input() {
    let s = Spec::from_value(&json!({"type": "cron", "cron": "0 7 * * 1-5"})).unwrap();
    assert_eq!(
        s,
        Spec::Cron {
            cron: "0 7 * * 1-5".into()
        }
    );
    let s = Spec::from_value(&json!({"type": "sun", "event": "sunset"})).unwrap();
    assert_eq!(
        s,
        Spec::Sun {
            event: SunEvent::Sunset,
            offset_minutes: 0
        }
    );
    let s = Spec::from_value(&json!({"type": "once", "at": "2030-01-02T07:30"})).unwrap();
    let Spec::Once { at } = &s else { panic!() };
    let local = at.with_timezone(&Local);
    assert_eq!(
        (local.year(), local.hour(), local.minute()),
        (2030, 7, 30),
        "no offset = local time"
    );
    let round_trip = Spec::from_json(&s.to_json()).unwrap();
    assert_eq!(round_trip, s);

    let err = Spec::from_value(&json!({"type": "hourly"}))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("\"type\":\"cron\""),
        "error shows the accepted forms: {err}"
    );
    assert!(Spec::from_value(&json!({"type": "once", "at": "tomorrow"})).is_err());
}

#[test]
fn describes() {
    assert_eq!(Spec::Every { minutes: 120 }.describe(), "every 2 h");
    assert_eq!(Spec::Every { minutes: 90 }.describe(), "every 1 h 30 min");
    assert_eq!(Spec::Every { minutes: 1440 }.describe(), "every 1 day(s)");
    assert_eq!(
        Spec::Sun {
            event: SunEvent::Sunrise,
            offset_minutes: -30
        }
        .describe(),
        "daily 30 min before sunrise"
    );
    assert_eq!(
        Spec::Sun {
            event: SunEvent::Sunset,
            offset_minutes: 0
        }
        .describe(),
        "daily at sunset"
    );
    let cron = Spec::Cron {
        cron: "0 7 * * *".into(),
    }
    .describe();
    assert!(cron.contains("(cron 0 7 * * *)"), "{cron}");
}

#[test]
fn validates() {
    let now = utc("2026-12-07T18:00:00Z");
    assert!(
        Spec::Cron {
            cron: "0 7 * * *".into()
        }
        .validate(60, now)
        .is_ok()
    );
    assert!(
        Spec::Cron {
            cron: "0 */2 * * *".into()
        }
        .validate(60, now)
        .is_ok()
    );
    let err = Spec::Cron {
        cron: "*/15 * * * *".into(),
    }
    .validate(60, now)
    .unwrap_err();
    assert!(err.to_string().contains("more often"), "{err}");
    let err = Spec::Cron {
        cron: "0,30 9 * * *".into(),
    }
    .validate(60, now)
    .unwrap_err();
    assert!(
        err.to_string().contains("more often"),
        "two runs 30 min apart: {err}"
    );
    assert!(
        Spec::Cron {
            cron: "0 0 7 * * *".into()
        }
        .validate(60, now)
        .is_err(),
        "six fields"
    );
    assert!(
        Spec::Cron {
            cron: "61 7 * * *".into()
        }
        .validate(60, now)
        .is_err()
    );
    assert!(Spec::Every { minutes: 30 }.validate(60, now).is_err());
    assert!(Spec::Every { minutes: 60 }.validate(60, now).is_ok());
    let past = Spec::Once {
        at: utc("2026-12-07T17:00:00Z").fixed_offset(),
    };
    assert!(past.validate(60, now).is_err());
    let future = Spec::Once {
        at: utc("2026-12-07T19:00:00Z").fixed_offset(),
    };
    assert!(future.validate(60, now).is_ok());
    assert!(
        Spec::Sun {
            event: SunEvent::Sunrise,
            offset_minutes: -800
        }
        .validate(60, now)
        .is_err()
    );
}

#[tokio::test]
async fn next_runs() {
    let now = utc("2026-12-07T18:00:00Z");
    let every = Spec::Every { minutes: 90 };
    assert_eq!(
        every.next_after(now, None).await.unwrap(),
        Some(utc("2026-12-07T19:30:00Z"))
    );

    let once = Spec::Once {
        at: utc("2026-12-07T19:00:00Z").fixed_offset(),
    };
    assert_eq!(
        once.next_after(now, None).await.unwrap(),
        Some(utc("2026-12-07T19:00:00Z"))
    );
    assert_eq!(
        once.next_after(utc("2026-12-07T19:00:00Z"), None)
            .await
            .unwrap(),
        None
    );

    let cron = Spec::Cron {
        cron: "0 7 * * *".into(),
    };
    let next = cron
        .next_after(now, None)
        .await
        .unwrap()
        .unwrap()
        .with_timezone(&Local);
    assert_eq!((next.hour(), next.minute()), (7, 0), "7:00 local");
    assert!(next.with_timezone(&Utc) > now);
    assert!(next.with_timezone(&Utc) - now <= Duration::days(1));

    let sun = Spec::Sun {
        event: SunEvent::Sunrise,
        offset_minutes: 0,
    };
    assert!(
        sun.next_after(now, None).await.is_err(),
        "needs Home Assistant"
    );
}

#[tokio::test]
async fn sun_offsets_land_on_the_right_day() {
    let sunrise = utc("2026-12-08T15:00:00Z");
    let sun = FixedSun(sunrise);
    // 30 min before tomorrow's sunrise.
    let before = Spec::Sun {
        event: SunEvent::Sunrise,
        offset_minutes: -30,
    };
    let now = utc("2026-12-08T02:00:00Z");
    assert_eq!(
        before.next_after(now, Some(&sun)).await.unwrap(),
        Some(utc("2026-12-08T14:30:00Z"))
    );
    // Between "sunrise - 30" and sunrise, the run is the day after.
    let now = utc("2026-12-08T14:45:00Z");
    assert_eq!(
        before.next_after(now, Some(&sun)).await.unwrap(),
        Some(utc("2026-12-09T14:30:00Z"))
    );
    // After sunset, "sunset + 60 min" may still be today though sun.sun
    // already reports tomorrow's sunset.
    let tomorrow_sunset = utc("2026-12-09T01:00:00Z");
    let after = Spec::Sun {
        event: SunEvent::Sunset,
        offset_minutes: 60,
    };
    let now = utc("2026-12-08T01:30:00Z"); // today's sunset was 00:58 or so
    assert_eq!(
        after
            .next_after(now, Some(&FixedSun(tomorrow_sunset)))
            .await
            .unwrap(),
        Some(utc("2026-12-08T02:00:00Z"))
    );
}

fn schedules(max: usize) -> Schedules {
    let mut config = Config::default();
    config.scheduler.max_schedules = max;
    Schedules::new(
        Arc::new(Store::open_in_memory().unwrap()),
        Arc::new(config),
        None,
    )
}

fn new(title: &str, spec: Spec) -> NewSchedule {
    NewSchedule {
        title: title.into(),
        prompt: "Summarise the weather".into(),
        kind: JobKind::Interactive,
        spec,
        catch_up: true,
        created_by_job: None,
    }
}

#[tokio::test]
async fn create_update_delete() {
    let s = schedules(2);
    let a = s
        .create(
            "",
            new(
                "Weather",
                Spec::Cron {
                    cron: "0 7 * * *".into(),
                },
            ),
        )
        .await
        .unwrap();
    assert!(a.row.enabled);
    assert!(a.row.next_run_at.is_some());
    assert_eq!(
        s.preview(a.spec.as_ref().unwrap(), 3).await.unwrap().len(),
        3
    );

    s.create("", new("Two", Spec::Every { minutes: 120 }))
        .await
        .unwrap();
    let err = s
        .create("", new("Three", Spec::Every { minutes: 120 }))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("maximum"), "{err}");
    assert!(
        s.create("", new("", Spec::Every { minutes: 120 }))
            .await
            .is_err()
    );

    // Pause, then resume: resuming computes a fresh next run.
    let paused = s
        .update(
            "",
            &a.row.id,
            SchedulePatch {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(!paused.row.enabled);
    s.store()
        .set_schedule_next(&a.row.id, Some("2000-01-01T00:00:00+00:00"))
        .unwrap();
    let resumed = s
        .update(
            "",
            &a.row.id,
            SchedulePatch {
                enabled: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(resumed.row.next_run_at.as_deref().unwrap() > "2026");

    let changed = s
        .update(
            "",
            &a.row.id,
            SchedulePatch {
                spec: Some(Spec::Every { minutes: 180 }),
                kind: Some(JobKind::Research),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(changed.describe(), "every 3 h");
    assert_eq!(changed.kind, JobKind::Research);
    assert!(
        s.update(
            "",
            &a.row.id,
            SchedulePatch {
                spec: Some(Spec::Every { minutes: 5 }),
                ..Default::default()
            }
        )
        .await
        .is_err()
    );

    assert!(s.delete("", &a.row.id).unwrap());
    assert!(s.get("", &a.row.id).unwrap().is_none());
    assert_eq!(s.list("").unwrap().len(), 1);
}
