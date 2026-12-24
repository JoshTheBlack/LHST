//! Dates and times as people read them.

use jiff::civil::Date;
use maud::{Html as Markup, html};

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
