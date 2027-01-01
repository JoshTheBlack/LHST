//! Incoming webhooks: secret addresses other apps send things to.
//!
//! Whoever has an address can do what it was made for and nothing else. It signs nobody in, and only
//! its hash is kept.

use crate::{
    App,
    auth::{Editor, Submitted, User, now},
    crypto,
    db::{int, json, parsed, text},
    error::{Fail, Res},
    outgoing,
    pages::{csrf, page},
    requests::{self, Outcome},
    vals,
};
use axum::{
    body::to_bytes,
    extract::{ConnectInfo, Request, State},
    http::{Extensions, HeaderMap},
    response::{Html, IntoResponse, Redirect, Response},
};
use maud::html;
use serde::{Deserialize, Serialize};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};
use utoipa::ToSchema;

/// The most a sender may post at once.
const LARGEST: usize = 64 << 10;

/// Something a webhook may do. Each has a list of these, so there can be more.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum May {
    /// Add titles to Requests.
    Requests,
}

/// Everything there is to tick, with its name in the form and what it says there.
const CHOICES: [(May, &str, &str); 1] = [(May::Requests, "requests", "Add titles to Requests")];

#[derive(Serialize, ToSchema)]
pub struct Webhook {
    pub id: String,
    pub name: String,
    pub made_by: String,
    pub may: Vec<May>,
    pub paused: bool,
    #[serde(skip)]
    pub created: i64,
    #[serde(skip)]
    pub used: i64,
}

impl App {
    pub async fn webhooks(&self) -> Res<Vec<Webhook>> {
        let rows = self.db().rows("SELECT id, name, made_by, may, paused, created, used FROM webhooks ORDER BY created DESC, id", &[]).await?;
        let hook = |r| Webhook {
            id: text(r, "id"),
            name: text(r, "name"),
            made_by: text(r, "made_by"),
            may: parsed(&text(r, "may")),
            paused: int(r, "paused") != 0,
            created: int(r, "created"),
            used: int(r, "used"),
        };
        Ok(rows.iter().map(hook).collect())
    }

    /// Returns its ID and its address, which is not kept and can't be shown again.
    pub async fn new_webhook(&self, by: &User, name: &str, may: &[May]) -> Res<(String, String)> {
        let name: String = name.trim().chars().take(80).collect();
        if name.is_empty() {
            return Err(Fail::bad("Say what the webhook is for."));
        }
        if may.is_empty() {
            return Err(Fail::bad("Choose what the webhook may do."));
        }
        let (id, secret) = (crypto::id(), crypto::token());
        self.db()
            .run(
                "INSERT INTO webhooks (id, name, hash, made_by, may, paused, created, used) VALUES (?, ?, ?, ?, ?, 0, ?, 0)",
                vals![&id, &name, crypto::hash(&secret), by.name.chars().take(190).collect::<String>(), json(may), now()],
            )
            .await?;
        self.record(&by.name, &format!("Created the webhook “{name}”")).await;
        Ok((id, self.cfg.link(&format!("/hooks/{secret}"))))
    }

    async fn webhook_name(&self, id: &str) -> Res<Option<String>> {
        Ok(self.db().row("SELECT name FROM webhooks WHERE id = ?", vals![id]).await?.map(|r| text(&r, "name")))
    }

    /// False if there is no such webhook.
    pub async fn pause_webhook(&self, by: &User, id: &str, paused: bool) -> Res<bool> {
        let Some(name) = self.webhook_name(id).await? else { return Ok(false) };
        if self.db().run("UPDATE webhooks SET paused = ? WHERE id = ? AND paused <> ?", vals![i64::from(paused), id, i64::from(paused)]).await? > 0 {
            self.record(&by.name, &format!("{} the webhook “{name}”", if paused { "Paused" } else { "Resumed" })).await;
        }
        Ok(true)
    }

    /// What it sent stays in the queue. False if there is no such webhook.
    pub async fn remove_webhook(&self, by: &User, id: &str) -> Res<bool> {
        let Some(name) = self.webhook_name(id).await? else { return Ok(false) };
        let gone = self.db().run("DELETE FROM webhooks WHERE id = ?", vals![id]).await? > 0;
        if gone {
            self.record(&by.name, &format!("Removed the webhook “{name}”")).await;
        }
        Ok(gone)
    }

    /// Takes in what another app posted to `/hooks/{secret}`.
    pub async fn received(&self, secret: Option<&str>, req: Request) -> Res<Outcome> {
        self.allow(&format!("from {}", caller(req.headers(), req.extensions())))?;
        // Before the body is looked at, so that an address that doesn't work gets the same answer whatever is sent to it.
        let found = match secret {
            Some(s) => self.db().row("SELECT id, name, may FROM webhooks WHERE hash = ? AND paused = 0", vals![crypto::hash(s)]).await?,
            None => None,
        };
        let hook = found.ok_or_else(|| Fail::new(404, "There's nothing at this address."))?;
        let id = text(&hook, "id");
        self.allow(&format!("webhook {id}"))?;
        self.db().run("UPDATE webhooks SET used = ? WHERE id = ?", vals![now(), &id]).await?;
        let body = to_bytes(req.into_body(), LARGEST).await.map_err(|_| Fail::bad("The request was too large or incomplete. The limit is 64 KB."))?;
        let Some(wish) = requests::read(&body)? else { return Ok(Outcome::Ignored) };
        if !parsed::<Vec<May>>(&text(&hook, "may")).contains(&May::Requests) {
            return Ok(Outcome::Ignored);
        }
        self.ask(&text(&hook, "name"), wish).await
    }
}

/// Who a request came from, for the limit. Only the last address in the header was written by the proxy in front of
/// the app. The ones before it are whatever the sender claimed.
pub fn caller(headers: &HeaderMap, more: &Extensions) -> String {
    let told = headers.get_all("x-forwarded-for").iter().next_back().and_then(|v| v.to_str().ok()?.rsplit(',').next()?.trim().parse::<IpAddr>().ok());
    let ip = told.or_else(|| more.get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip()));
    match ip.map(|ip| ip.to_canonical()) {
        // One household or server usually has all the addresses that begin the same.
        Some(IpAddr::V6(ip)) => format!("{:x?}", &ip.segments()[..4]),
        Some(ip) => ip.to_string(),
        None => String::new(),
    }
}

// ---- Page ----

pub async fn show(State(app): State<Arc<App>>, Editor(user): Editor) -> Res<Html<String>> {
    hooks_page(&app, &user, None, None).await
}

async fn hooks_page(app: &App, user: &User, fresh: Option<&str>, note: Option<&str>) -> Res<Html<String>> {
    let (all, out) = (app.webhooks().await?, outgoing::section(app, user).await?);
    let button = |id: &str, action: &str, label: &str| crate::admin::row_button(user, "/admin/webhooks", action, id, label);
    Ok(page(
        user,
        "Webhooks",
        "/admin/webhooks",
        html! {
            h1 { "Webhooks" }
            @if let Some(n) = note { p .notice role="status" { (n) } }
            (out)
            h2 #incoming { "Incoming" }
            p .soft { "An incoming webhook is a secret address that another app sends things to. What it sends waits under " a href="/requests" { "Requests" } " until an editor adds it. The fields it can send are described at " a href="/api/openapi.json" { "/api/openapi.json" } "." }
            @if let Some(address) = fresh {
                div .notice role="status" {
                    p { "Copy this address now and paste it into the other app. It won't be shown again." }
                    code .secret #fresh { (address) }
                    // Shown by the script, because copying needs one.
                    p { button type="button" data-copy="fresh" hidden { "Copy" } }
                }
            }
            form .panel method="post" {
                (csrf(user))
                label .field { span { "What is it for?" } input name="name" required maxlength="80"; }
                fieldset { legend { "What it may do" }
                    @for (_, name, label) in CHOICES { label .tick { input type="checkbox" name="may" value=(name) checked; span { (label) } } }
                }
                button .main name="do" value="add" { "Create webhook" }
            }
            p .soft { "Anyone who has the address can use it, but only for what's ticked. It can't read anything or change the tracker. If it gets out, remove the webhook and make another." }
            @if !all.is_empty() {
                ul .list.panel {
                    @for h in &all {
                        li .row {
                            span .what {
                                strong { (h.name) }
                                small { "made by " (h.made_by) " on " (requests::moment(h.created)) }
                                small { @if h.used == 0 { "never used" } @else { "last used " (requests::moment(h.used)) } }
                            }
                            @for (_, _, label) in CHOICES.iter().filter(|c| h.may.contains(&c.0)) { span .tag { (label) } }
                            @if h.paused { span .tag { "Paused" } (button(&h.id, "resume", "Resume")) } @else { (button(&h.id, "pause", "Pause")) }
                            (button(&h.id, "remove", "Remove"))
                        }
                    }
                }
            }
        },
    ))
}

pub async fn change(State(app): State<Arc<App>>, s: Submitted) -> Res<Response> {
    let id = s.form.get("id");
    let there = match s.form.get("do") {
        way if way.starts_with("out-") => {
            let note = outgoing::change(&app, &s.user, &s.form).await?;
            return Ok(hooks_page(&app, &s.user, None, Some(note)).await?.into_response());
        }
        "add" => {
            let may: Vec<May> = CHOICES.iter().filter(|c| s.form.0.iter().any(|(k, v)| k == "may" && v == c.1)).map(|c| c.0).collect();
            let (_, address) = app.new_webhook(&s.user, s.form.get("name"), &may).await?;
            return Ok(hooks_page(&app, &s.user, Some(&address), None).await?.into_response());
        }
        way @ ("pause" | "resume") => app.pause_webhook(&s.user, id, way == "pause").await?,
        "remove" => app.remove_webhook(&s.user, id).await?,
        _ => return Err(Fail::bad("The form was not understood.")),
    };
    if there { Ok(Redirect::to("/admin/webhooks").into_response()) } else { Err(Fail::new(404, "That webhook is no longer there.")) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;

    #[test]
    fn only_the_proxy_says_who_is_calling() {
        let from = |told: &[&str]| {
            let mut r = Request::builder();
            for t in told {
                r = r.header("x-forwarded-for", *t);
            }
            let mut r = r.body(Body::empty()).unwrap();
            r.extensions_mut().insert(ConnectInfo(SocketAddr::from(([10, 0, 0, 9], 5))));
            caller(r.headers(), r.extensions())
        };
        assert_eq!(from(&[]), "10.0.0.9");
        assert_eq!(from(&["1.2.3.4, 5.6.7.8"]), "5.6.7.8");
        assert_eq!(from(&["1.2.3.4", "5.6.7.8"]), "5.6.7.8");
        assert_eq!(from(&["<b>"]), "10.0.0.9");
        assert_eq!(from(&["::ffff:5.6.7.8"]), "5.6.7.8");
        assert_eq!(from(&["2001:db8:1:2::1"]), from(&["2001:db8:1:2:ffff::9"]));
        assert_ne!(from(&["2001:db8:1:2::1"]), from(&["2001:db8:1:3::1"]));
    }
}
