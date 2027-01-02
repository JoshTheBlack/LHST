//! Dates and times as people read them.

use crate::{App, error::Res};
use jiff::civil::{Date, Weekday};
use maud::{Html as Markup, html};
use std::sync::atomic::{AtomicI8, Ordering::Relaxed};

/// The days a week can start on, as the setting saves them.
pub const WEEK_DAYS: [&str; 7] = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];

/// Where the week starts, counted from Monday. Kept here because every timeline needs it.
static WEEK_START: AtomicI8 = AtomicI8::new(6);

pub fn week_start() -> Weekday {
    Weekday::from_monday_zero_offset(WEEK_START.load(Relaxed)).unwrap_or(Weekday::Sunday)
}

impl App {
    pub async fn load_week_start(&self) -> Res<()> {
        let saved = self.setting("week_start").await?;
        let n = WEEK_DAYS.iter().position(|d| saved.as_deref() == Some(*d)).unwrap_or(6);
        WEEK_START.store(n as i8, Relaxed);
        Ok(())
    }
}

/// US Eastern time, which the Lorehounds plan by. Its rule is written out because the app's image has no time zone files.
pub fn eastern() -> jiff::tz::TimeZone {
    jiff::tz::TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").expect("a valid rule")
}

/// Today's date in US Eastern time.
pub fn today() -> Date {
    eastern().to_datetime(jiff::Timestamp::now()).date()
}

pub fn day(v: &str) -> Option<Date> {
    v.get(..10)?.parse().ok()
}

pub fn long(v: &str) -> String {
    let date = day(v).map_or(v.into(), |d| d.strftime("%b %-d, %Y").to_string());
    match v.get(11..16) {
        Some(time) => format!("{date}, {} ET", crate::store::clock(time)),
        None => date,
    }
}

/// A date the browser rewrites the way its owner is used to. One with a time also moves to their time zone;
/// one without never does, or a premiere would seem to be a day early in half the world.
pub fn dated(v: &str) -> Markup {
    html! { time datetime=(v) data-local[day(v).is_some()] { (long(v)) } }
}
