//! Pages for looking after the app. Editors can use trackers and logos, and make API keys of their
//! own. People, secrets, storage and activity are for administrators only.

use crate::{
    App,
    auth::{Admin, Editor, KEY_OWNER_LIMIT, Submitted, User, check_csrf, now, only_editors},
    crypto,
    db::{Db, int, text},
    error::{Fail, Res},
    invite::{Invited, Provider},
    logos::{self, Logo},
    pages::{csrf, logo_link, page},
    pictures::Bucket,
    tmdb::Kind,
    tracker::OTHER,
    vals,
};
use axum::{
    body::Bytes,
    extract::{Multipart, State},
    http::HeaderMap,
    response::{Html, IntoResponse, Redirect, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use maud::{Html as Markup, html};
use serde::Deserialize;
use std::{collections::HashMap, sync::Arc};
use utoipa::ToSchema;

type AppState = State<Arc<App>>;

fn date(t: i64) -> String {
    jiff::Timestamp::from_second(t).ok().filter(|_| t > 0).map_or("Never".into(), |d| d.strftime("%Y-%m-%d %H:%M UTC").to_string())
}

// ---- What can be changed ----
//
// The pages and the API both go through these, so a rule can't hold in one and be missing in the other.

/// Whether a new person is invited, and how.
#[derive(Clone, Copy, Default, PartialEq, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Invitation {
    #[default]
    None,
    /// Only return the link.
    Link,
    /// Email the link to them as well.
    Email,
}

pub struct Moved {
    pub copied: u64,
    pub engine: &'static str,
    /// False when the server's configuration decides which database is used.
    pub switched: bool,
}

impl App {
    /// The email and role of someone else on the list. Blocking changes to yourself also
    /// guarantees that at least one administrator always remains.
    async fn other_person(&self, by: &User, id: &str) -> Res<(String, String)> {
        if id == by.id {
            return Err(Fail::bad("You can't change your own access. Ask another administrator."));
        }
        let r = self.db().row("SELECT email, role FROM users WHERE id = ?", vals![id]).await?;
        r.map(|r| (text(&r, "email"), text(&r, "role"))).ok_or_else(|| Fail::bad("That person is no longer on the list."))
    }

    /// Returns the new person's ID, and their invitation if one was asked for. A failed
    /// invitation is reported separately because the person has still been added.
    pub async fn new_person(&self, by: &User, email: &str, admin: bool, invite: Invitation) -> Res<(String, Option<Res<Invited>>)> {
        let (db, email) = (self.db(), email.trim().to_lowercase());
        add_person(&db, &email, admin).await?;
        self.record(&by.name, &format!("Added {email} to the app")).await;
        let id = db.row("SELECT id FROM users WHERE email = ?", vals![&email]).await?.map(|r| text(&r, "id")).unwrap_or_default();
        let invited = match invite {
            Invitation::None => None,
            how => Some(self.invite_person(by, &id, how == Invitation::Email).await.map(|(_, i)| i)),
        };
        Ok((id, invited))
    }

    pub async fn invite_person(&self, by: &User, id: &str, send: bool) -> Res<(String, Invited)> {
        let (email, _) = self.other_person(by, id).await?;
        let i = self.invite(id, send).await?;
        self.record(&by.name, &format!("Invited {email}")).await;
        Ok((email, i))
    }

    pub async fn uninvite_person(&self, by: &User, id: &str) -> Res<()> {
        let (email, _) = self.other_person(by, id).await?;
        self.cancel_invite(id).await?;
        self.record(&by.name, &format!("Cancelled the invitation for {email}")).await;
        Ok(())
    }

    /// Switches between the two roles when `admin` is not given.
    pub async fn change_role(&self, by: &User, id: &str, admin: Option<bool>) -> Res<()> {
        let (email, now) = self.other_person(by, id).await?;
        let role = if admin.unwrap_or(now != "admin") { "admin" } else { "editor" };
        self.db().run("UPDATE users SET role = ? WHERE id = ?", vals![role, id]).await?;
        self.record(&by.name, &format!("Changed {email} to {role}")).await;
        Ok(())
    }

    /// Returns the person's email, and whether any invitation they had is now cancelled.
    pub async fn remove_person(&self, by: &User, id: &str) -> Res<(String, bool)> {
        let (email, _) = self.other_person(by, id).await?;
        let db = self.db();
        // The person first. Sessions and keys only count together with their owner, so this alone ends every kind of access.
        db.run("DELETE FROM users WHERE id = ?", vals![id]).await?;
        db.run("DELETE FROM sessions WHERE user_id = ?", vals![id]).await?;
        db.run("DELETE FROM api_keys WHERE user_id = ?", vals![id]).await?;
        self.record(&by.name, &format!("Removed {email}")).await;
        // Removing access comes first, so a provider that is down can't prevent it.
        let cancelled = self.cancel_invite(id).await;
        if let Err(f) = &cancelled {
            f.log();
        }
        Ok((email, cancelled.is_ok()))
    }

    pub async fn connect_link(&self, by: &User, link: &str, year: i64) -> Res<()> {
        if !(2000..=2100).contains(&year) {
            return Err(Fail::bad("Please enter the tracker's year."));
        }
        if self.own() {
            return self.add_year(by, year).await.map(|_| ());
        }
        let (name, source) = self.find_database(link).await?;
        connect(self, by, &name, &source, year).await
    }

    pub async fn rename_tracker(&self, by: &User, id: &str, name: &str) -> Res<()> {
        let name: String = name.trim().chars().take(100).collect();
        if name.is_empty() || !self.own() {
            return Err(Fail::bad("Please enter a name."));
        }
        if !self.trackers().await?.iter().any(|t| t.id == id) {
            return Err(Fail::new(404, "There is no such tracker."));
        }
        self.db().run("UPDATE trackers SET name = ? WHERE id = ?", vals![&name, id]).await?;
        self.record(&by.name, &format!("Renamed a tracker to {name}")).await;
        Ok(())
    }

    pub async fn make_main(&self, id: &str) -> Res<()> {
        // Checked first, because an unknown ID would otherwise leave no main tracker at all.
        if !self.trackers().await?.iter().any(|t| t.id == id) {
            return Err(Fail::new(404, "That tracker is no longer connected."));
        }
        self.db().run("UPDATE trackers SET main = CASE WHEN id = ? THEN 1 ELSE 0 END", vals![id]).await?;
        Ok(())
    }

    /// False if there was no such tracker.
    pub async fn disconnect(&self, by: &User, id: &str) -> Res<bool> {
        if self.own() {
            let Some(t) = self.trackers().await?.into_iter().find(|t| t.id == id) else { return Ok(false) };
            if !self.own_titles(&t.source).await?.is_empty() {
                return Err(Fail::bad("That year still has titles. Remove them first."));
            }
        }
        let gone = self.db().run("DELETE FROM trackers WHERE id = ?", vals![id]).await? > 0;
        if gone {
            self.record(&by.name, "Disconnected a tracker").await;
        }
        Ok(gone)
    }

    /// Keeps an uploaded logo, or forgets the stored one when no image is given, so the next use fetches it again.
    pub async fn change_logo(&self, by: &User, slot: &str, image: Option<&[u8]>) -> Res<()> {
        if slot.is_empty() || slot.len() > 100 {
            return Err(Fail::bad("That isn't a name a logo can have."));
        }
        match image {
            None => {
                self.db().run("DELETE FROM logos WHERE platform = ?", vals![slot]).await?;
                self.record(&by.name, &format!("Removed the custom {slot} logo")).await;
            }
            Some([]) => return Err(Fail::bad("Choose an image first.")),
            Some(file) => {
                self.save_logo(slot, "custom", &logos::custom(file)?).await?;
                self.record(&by.name, &format!("Changed the {slot} logo")).await;
            }
        }
        Ok(())
    }

    pub async fn fetch_logos(&self, by: &User) -> Res<(usize, Vec<String>)> {
        let (got, failed) = self.fetch_missing_logos().await?;
        if got > 0 {
            self.record(&by.name, &format!("Fetched {got} logos from TMDB")).await;
        }
        Ok((got, failed))
    }

    /// Returns the key itself, which is not kept and can't be shown again.
    pub async fn new_key(&self, by: &User, name: &str, days: i64, full: bool) -> Res<String> {
        let name: String = name.trim().chars().take(80).collect();
        if name.is_empty() {
            return Err(Fail::bad("Say what the key is for."));
        }
        // Refused even though such a key would do no more than the editor can today, because it
        // would turn into an administrator's key if they were ever promoted.
        if full && !by.admin {
            return Err(Fail::new(403, "Only administrators can create keys with full access."));
        }
        if ![30, 90, 365].contains(&days) {
            return Err(Fail::bad("A key can last 30, 90 or 365 days."));
        }
        let (key, access) = (format!("lhst_{}", crypto::token()), if full { "full" } else { "standard" });
        self.db()
            .run(
                "INSERT INTO api_keys (id, user_id, name, hash, created, expires, used, access) VALUES (?, ?, ?, ?, ?, ?, 0, ?)",
                vals![crypto::id(), &by.id, &name, crypto::hash(&key), now(), now() + days * 86400, access],
            )
            .await?;
        self.record(&by.name, &format!("Created the API key “{name}” with {access} access")).await;
        Ok(key)
    }

    /// Administrators can revoke anyone's key, and editors their own. False if there was no such key.
    pub async fn revoke_key(&self, by: &User, id: &str) -> Res<bool> {
        let db = self.db();
        let gone = match by.admin {
            true => db.run("DELETE FROM api_keys WHERE id = ?", vals![id]).await?,
            false => db.run("DELETE FROM api_keys WHERE id = ? AND user_id = ?", vals![id, &by.id]).await?,
        } > 0;
        if gone {
            self.record(&by.name, "Revoked an API key").await;
        }
        Ok(gone)
    }

    pub async fn change_setting(&self, by: &User, name: &str, value: &str) -> Res<()> {
        let (name, label) = match name {
            "notion_token" => ("notion_token", "Notion"),
            "browse_public" if matches!(value, "yes" | "no") => ("browse_public", "public Browse"),
            "suggestions" if matches!(value, "yes" | "no") => ("suggestions", "suggestions"),
            "week_start" if crate::dates::WEEK_DAYS.contains(&value) => ("week_start", "start of the week"),
            "tmdb_key" => ("tmdb_key", "TMDB"),
            _ => return Err(Fail::new(404, "There is no such setting.")),
        };
        if self.pinned(name).is_some() || value.is_empty() || value.len() > 500 || !value.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Fail::bad("That key can't be saved."));
        }
        self.save_setting(name, value).await?;
        self.record(&by.name, &format!("Changed the {label} {}", if matches!(name, "browse_public" | "suggestions" | "week_start") { "setting" } else { "key" })).await;
        if name == "suggestions" {
            self.load_suggesting().await?;
        }
        if name == "week_start" {
            self.load_week_start().await?;
        }
        Ok(())
    }

    /// Tries the storage out, then uses it for new pictures.
    pub async fn set_bucket(&self, by: &User, b: Bucket) -> Res<()> {
        if self.cfg.bucket.is_some() {
            return Err(Fail::bad("The storage is set by the server's configuration."));
        }
        // Pictures already in one bucket couldn't be found in another.
        let elsewhere = self.bucket().await?.is_some_and(|old| (old.endpoint, old.bucket) != (b.endpoint.clone(), b.bucket.clone()));
        if elsewhere && self.db().row("SELECT id FROM pictures WHERE place = 's3'", &[]).await?.is_some() {
            return Err(Fail::bad("There are pictures in the present storage. Bring them back into the database first, then set up the new one."));
        }
        b.try_out(&self.storage_http).await.map_err(|mut f| {
            // Only an administrator sees this, and it's what tells a wrong address from a wrong key.
            if !f.detail.is_empty() {
                f.message += &format!(" Nothing was saved. The reason given: {}.", f.detail);
            }
            f
        })?;
        self.save_setting("s3", &crate::db::json(&b)).await?;
        self.record(&by.name, &format!("Set up picture storage in the bucket “{}”", b.bucket)).await;
        Ok(())
    }

    /// Copies everything to another database and starts using it. Without an address, that is a new local file.
    pub async fn move_storage(&self, by: &User, url: Option<&str>) -> Res<Moved> {
        let pinned = self.cfg.database_url.is_some();
        let local;
        let url = match url {
            // A path chosen by a caller could point at any file the app can reach.
            Some(u) if u.starts_with("sqlite") => return Err(Fail::bad("Enter a MySQL, MariaDB or PostgreSQL address.")),
            Some(u) => u,
            None if pinned => return Err(Fail::bad("The database is set by the server's configuration.")),
            None => {
                local = format!("sqlite://{}/app-{}.db?mode=rwc", self.cfg.data_dir, now());
                &local
            }
        };
        let target = Db::connect(url).await?;
        // Titles changed after they were copied would stay behind.
        let _only = self.editing.lock().await;
        let (copied, engine) = (self.db().copy_to(&target).await?, target.engine);
        if !pinned {
            // Saved before switching, so a restart never goes back to the old database by surprise.
            let path = pointer(&self.cfg.data_dir);
            let sealed = self.vault.seal("database", url);
            std::fs::write(format!("{path}.new"), sealed).and_then(|_| std::fs::rename(format!("{path}.new"), &path)).map_err(|e| {
                Fail::new(500, "Everything was copied, but the new address couldn't be saved, so nothing has switched. Check that the data folder is writable.").detail(e)
            })?;
            self.use_db(target);
            self.find_titles().await?;
        }
        self.record(&by.name, &format!("Copied {copied} records to {engine}")).await;
        Ok(Moved { copied, engine, switched: !pinned })
    }
}

pub fn row_button(user: &User, to: &str, action: &str, id: &str, label: &str) -> Markup {
    html! { form method="post" action=(to) { (csrf(user)) input type="hidden" name="id" value=(id); button .quiet name="do" value=(action) { (label) } } }
}

// ---- People ----

pub async fn add_person(db: &Db, email: &str, admin: bool) -> Res<()> {
    let email = email.trim().to_lowercase();
    if email.len() > 180 || !email.split_once('@').is_some_and(|(a, b)| !a.is_empty() && b.contains('.')) || email.contains(char::is_whitespace) {
        return Err(Fail::bad("Please enter a full email address."));
    }
    let added = db
        .claim(
            "INSERT INTO users (id, email, name, role, ident, created, confirmed) VALUES (?, ?, ?, ?, ?, ?, 0)",
            vals![crypto::id(), &email, &email, if admin { "admin" } else { "editor" }, format!("new:{email}"), now()],
        )
        .await?;
    if added { Ok(()) } else { Err(Fail::bad("That person is already on the list.")) }
}

pub async fn people(State(app): AppState, a: Admin) -> Res<Html<String>> {
    people_page(&app, &a, None).await
}

async fn people_page(app: &App, a: &Admin, said: Option<Markup>) -> Res<Html<String>> {
    let rows = app
        .db()
        .rows(
            "SELECT u.id, u.email, u.name, u.role, u.ident, u.confirmed, COALESCE(i.expires, 0) AS invited FROM users u LEFT JOIN invites i ON i.user_id = u.id ORDER BY u.email",
            &[],
        )
        .await?;
    let invites = app.cfg.invites.is_some();
    Ok(page(
        &a.0,
        "People",
        "/admin/people",
        html! {
            h1 { "People" }
            p .soft { "Someone can use the app only if they're listed here and your sign-in provider lets them in. Removing them signs them out straight away and turns off their API keys." }
            @if let Some(m) = said { (m) }
            form .inline.panel method="post" {
                (csrf(&a.0))
                label .field { span { "Email address" } input type="email" name="email" required maxlength="180"; }
                label .field { span { "Role" } select name="role" { option value="editor" { "Editor: adds titles, manages trackers and logos" } option value="admin" { "Administrator: also manages people, keys and settings" } } }
                @if invites {
                    label .field { span { "Invitation" } select name="invite" {
                        option value="email" { "Email it to them" }
                        option value="link" { "Give me a link to send" }
                        option value="none" { "None: they can already sign in" }
                    } }
                }
                button .main name="do" value="add" { "Add person" }
            }
            ul .list.panel {
                @for r in &rows {
                    @let id = text(r, "id");
                    @let new = text(r, "ident").starts_with("new:");
                    @let until = int(r, "invited");
                    li .row {
                        span .what {
                            strong { (text(r, "name")) }
                            small {
                                (text(r, "email")) " · "
                                @if !new { "last confirmed " (date(int(r, "confirmed"))) }
                                @else if until > now() { "invited until " (date(until)) }
                                @else if until > 0 { "invitation expired" }
                                @else { "hasn't signed in yet" }
                            }
                        }
                        span .tag { @if text(r, "role") == "admin" { "Administrator" } @else { "Editor" } }
                        @if id != a.0.id {
                            @if new && invites {
                                (row_button(&a.0, "/admin/people", "email", &id, if until > 0 { "Email again" } else { "Email invitation" }))
                                (row_button(&a.0, "/admin/people", "invite", &id, if until > 0 { "New link" } else { "Get link" }))
                                @if until > now() { (row_button(&a.0, "/admin/people", "cancel", &id, "Cancel invite")) }
                            }
                            (row_button(&a.0, "/admin/people", "role", &id, if text(r, "role") == "admin" { "Make editor" } else { "Make administrator" }))
                            (row_button(&a.0, "/admin/people", "remove", &id, "Remove"))
                        } @else { span .soft { "You" } }
                    }
                }
            }
        },
    ))
}

fn invitation(app: &App, email: &str, i: &Invited) -> Markup {
    html! {
        div .notice role="status" {
            @if let Some(w) = &i.warning { p { strong { (w) } } }
            @if i.emailed { p { "The invitation is being emailed to " (email) ". If it doesn't arrive, send them this link:" } }
            @else { p { "Send this link to " (email) ":" } }
            code .secret { (i.link) }
            p .soft {
                "It works once, until " (date(i.expires)) ", and won't be shown again. Any earlier link for them has stopped working. Whoever opens it gets this person's access, so send it privately. "
                @if app.cfg.invites.as_ref().is_some_and(|s| s.provider == Provider::PocketId) { "They must sign up with exactly this email address. " }
                "Afterwards they sign in at " (app.cfg.link("/")) "."
            }
        }
    }
}

pub async fn change_people(State(app): AppState, s: Submitted) -> Res<Response> {
    let Submitted { user, form, .. } = s.admin()?;
    let (a, id) = (Admin(user), form.get("id"));
    let mut said = None;
    match form.get("do") {
        "add" => {
            let email = form.get("email").trim().to_lowercase();
            let how = match form.get("invite") {
                _ if app.cfg.invites.is_none() => Invitation::None,
                "link" => Invitation::Link,
                "email" => Invitation::Email,
                _ => Invitation::None,
            };
            said = app.new_person(&a.0, &email, form.get("role") == "admin", how).await?.1.map(|r| match r {
                Ok(i) => invitation(&app, &email, &i),
                Err(f) => {
                    f.log();
                    html! { p .notice.bad role="alert" { (email) " was added, but not invited. " (f.message) " You can try again with the buttons next to their name." } }
                }
            });
        }
        how @ ("invite" | "email") => {
            let (email, i) = app.invite_person(&a.0, id, how == "email").await?;
            said = Some(invitation(&app, &email, &i));
        }
        "cancel" => app.uninvite_person(&a.0, id).await?,
        "role" => app.change_role(&a.0, id, None).await?,
        "remove" => {
            let (email, cancelled) = app.remove_person(&a.0, id).await?;
            if !cancelled {
                said = Some(html! { p .notice.bad role="alert" { (email) " " (STILL_INVITED) } });
            }
        }
        _ => return Err(Fail::bad("The form was not understood.")),
    }
    // Only an answer that must be shown once is worth skipping the redirect for.
    match said {
        Some(m) => Ok(people_page(&app, &a, Some(m)).await?.into_response()),
        None => Ok(Redirect::to("/admin/people").into_response()),
    }
}

pub const STILL_INVITED: &str = "was removed and can't use the app, but their invitation couldn't be cancelled. Until it expires, it can still create an account at your sign-in provider. Cancel it there if that matters.";

// ---- Trackers ----

/// The years, once titles are kept in the app.
async fn years(app: &App, user: &User) -> Res<Html<String>> {
    let list = app.trackers().await?;
    let titles = app.all_titles().await?;
    let next = list.iter().map(|t| t.year + 1).max().unwrap_or(crate::dates::today().year() as i64);
    let thrown = app.thrown().await?.len();
    Ok(page(
        user,
        "Trackers",
        "/admin/trackers",
        html! {
            h1 { "Trackers" }
            p .soft { "One for each year. Titles go to the year they start in, and undated titles go to the main one. A show that runs into another year is in both, as one title. " @if !app.in_step().await? { "This year and the next two are added by themselves when a title needs them. " } "Every year shares the same views, which are set up under " a href="/admin/layout" { "Layout" } "." }
            @if !list.is_empty() {
                ul .list.panel {
                    @for t in &list {
                        @let n = titles.iter().filter(|x| x.source == t.source).count();
                        li .row {
                            form .what.inline method="post" { (csrf(user)) input type="hidden" name="id" value=(t.id); input name="name" value=(t.name) required maxlength="100" aria-label={ "Name of the " (t.year) " tracker" }; button name="do" value="rename" { "Rename" } }
                            small { (t.year) " · " (n) " titles" }
                            @if t.main { span .tag { "Main" } } @else { (row_button(user, "/admin/trackers", "main", &t.id, "Make main")) }
                            @if n == 0 { (row_button(user, "/admin/trackers", "remove", &t.id, "Remove")) }
                        }
                    }
                }
            }
            div .actions {
                a .button.main href={ "/admin/trackers/new/" (next) } { "Add " (next) }
                a .button href="/admin/trash" { "Trash (" (thrown) ")" }
            }
        },
    ))
}

pub async fn trash(State(app): AppState, Editor(user): Editor) -> Res<Html<String>> {
    let list = app.thrown().await?;
    Ok(page(
        &user,
        "Trash",
        "/admin/trash",
        html! {
            h1 { "Trash" }
            @if !app.own() { p .empty { "Titles are kept in Notion at the moment, so removed ones are in Notion's own trash." } }
            @else if list.is_empty() { p .empty { "Nothing here. Titles you remove can be restored from this page." } }
            @else {
                p .soft { "Removed titles stay here until someone deletes them for good." }
                ul .list.panel {
                    @for (t, years) in &list {
                        li .row {
                            span .what { strong { (t.one("Title")) } small { (t.one("Season")) @if !years.is_empty() { " · " (years.iter().map(i64::to_string).collect::<Vec<_>>().join(" and ")) } " · removed " (date(t.removed)) } }
                            (row_button(&user, "/admin/trash", "restore", &t.id, "Restore"))
                            @if user.admin { (row_button(&user, "/admin/trash", "delete", &t.id, "Delete for good")) }
                        }
                    }
                }
                @if user.admin { details { summary { "Empty the trash" } (row_button(&user, "/admin/trash", "empty", "", "Delete all of these for good")) } }
            }
        },
    ))
}

pub async fn change_trash(State(app): AppState, s: Submitted) -> Res<Redirect> {
    let id = s.form.get("id").to_string();
    match s.form.get("do") {
        "restore" => {
            app.restore(&s.user, &id).await?;
            return Ok(Redirect::to(&format!("/title/{id}")));
        }
        "delete" if !id.is_empty() => app.empty_trash(&s.admin()?.user, Some(&id)).await?,
        "empty" => app.empty_trash(&s.admin()?.user, None).await?,
        _ => return Err(Fail::bad("The form was not understood.")),
    };
    Ok(Redirect::to("/admin/trash"))
}

pub async fn trackers(State(app): AppState, Editor(user): Editor) -> Res<Html<String>> {
    if app.own() {
        return years(&app, &user).await;
    }
    let list = app.trackers().await?;
    // Connected trackers can still be managed here when Notion can't be reached.
    let available = app.available().await;
    Ok(page(
        &user,
        "Trackers",
        "/admin/trackers",
        html! {
            h1 { "Trackers" }
            p .soft { "Titles go to the tracker for the year they start. Undated titles go to the main one." }
            h2 { "Connect a tracker" }
            @match &available {
                Err(f) => { p .notice.bad role="alert" { (f.message) } }
                Ok(found) if found.is_empty() => {
                    p .empty { "No other trackers are shared with this app. To share one, open it in Notion, choose ••• → " strong { "Connections" } ", and add the connection this app uses. It can take a minute to appear here." }
                }
                Ok(found) => {
                    ul .list.panel {
                        @for t in found {
                            li { form .row method="post" {
                                (csrf(&user))
                                input type="hidden" name="link" value=(t.id);
                                span .what { strong { @if t.name.is_empty() { "Untitled" } @else { (t.name) } } }
                                input type="number" name="year" min="2000" max="2100" size="6" required value=[t.year] aria-label={ "Year of " (t.name) };
                                button name="do" value="add" { "Connect" }
                            } }
                        }
                    }
                }
            }
            details {
            summary { "Use a link instead" }
            form .inline.panel method="post" {
                (csrf(&user))
                label .field { span { "Link to the tracker in Notion" } input name="link" required maxlength="500" placeholder="https://www.notion.so/…"; }
                label .field.short { span { "Year" } input type="number" name="year" min="2000" max="2100" required; }
                button .main name="do" value="add" { "Connect" }
            }
            }
            @if !list.is_empty() { h2 { "Connected" } }
            @if let Some(next) = list.iter().map(|t| t.year + 1).max() {
                p { a .button href={ "/admin/trackers/new/" (next) } { "Set up the " (next) " tracker" } }
            }
            @if !list.is_empty() {
                ul .list.panel {
                    @for t in &list {
                        li .row {
                            span .what { strong { (t.name) } small { (t.year) } }
                            @if t.main { span .tag { "Main" } } @else { (row_button(&user, "/admin/trackers", "main", &t.id, "Make main")) }
                            (row_button(&user, "/admin/trackers", "remove", &t.id, "Disconnect"))
                        }
                    }
                }
                p .soft { "Disconnecting only removes the tracker from this app. Nothing in Notion changes." }
            }
        },
    ))
}

pub async fn connect(app: &App, user: &User, name: &str, source: &str, year: i64) -> Res<()> {
    let fields = app.fields(source).await?;
    if let Some(missing) = crate::notion::NEEDED.iter().find(|n| !fields.iter().any(|f| f.name == **n)) {
        return Err(Fail::bad(format!("That database has no “{missing}” field, so it doesn't look like a show tracker.")));
    }
    let all = app.trackers().await?;
    if let Some(t) = all.iter().find(|t| t.year == year) {
        // Two trackers for one year would make choosing by date a coin toss.
        return Err(Fail::bad(format!("{year} already has a tracker, {}. Disconnect it first to use another.", t.name)));
    }
    let name: String = if name.contains(&year.to_string()) { name.into() } else { format!("{name} ({year})") }.trim().chars().take(100).collect();
    if !app
        .db()
        .claim("INSERT INTO trackers (id, name, data_source, year, main) VALUES (?, ?, ?, ?, ?)", vals![crypto::id(), &name, source, year, i64::from(all.is_empty())])
        .await?
    {
        return Err(Fail::bad("That tracker is already connected."));
    }
    app.record(&user.name, &format!("Connected {name}")).await;
    Ok(())
}

pub async fn change_trackers(State(app): AppState, s: Submitted) -> Res<Redirect> {
    let id = s.form.get("id");
    match s.form.get("do") {
        "add" => app.connect_link(&s.user, s.form.get("link"), s.form.get("year").parse().unwrap_or(0)).await?,
        "main" => app.make_main(id).await?,
        "rename" => app.rename_tracker(&s.user, id, s.form.get("name")).await?,
        "remove" => {
            app.disconnect(&s.user, id).await?;
        }
        _ => return Err(Fail::bad("The form was not understood.")),
    }
    Ok(Redirect::to("/admin/trackers"))
}

// ---- Logos ----

pub async fn logos(State(app): AppState, Editor(user): Editor) -> Res<Html<String>> {
    logos_page(&app, &user, None).await
}

pub async fn fetch_logos(State(app): AppState, s: Submitted) -> Res<Html<String>> {
    let (got, failed) = app.fetch_logos(&s.user).await?;
    let mut said = format!("Fetched {got} {}.", if got == 1 { "logo" } else { "logos" });
    if !failed.is_empty() {
        said += &format!(" Nothing suitable was found for {}. You can upload those yourself.", failed.join(", "));
    }
    logos_page(&app, &s.user, Some(&said)).await
}

async fn logos_page(app: &App, user: &User, said: Option<&str>) -> Res<Html<String>> {
    if app.trackers().await?.is_empty() {
        return Ok(page(user, "Logos", "/admin/logos", html! { h1 { "Logos" } p .empty { "Connect a tracker first." } }));
    }
    let cards = app.logo_cards().await?;
    Ok(page(
        user,
        "Logos",
        "/admin/logos",
        html! {
            h1 { "Logos" }
            p .soft { "These become the icons on tracker rows. A logo you upload is kept until you remove it. Anything without one gets a logo from TMDB the first time it's used: the streaming service for shows, and the studio for movies." }
            p .soft { "The list is every Studio/Platform option. Add one " @if app.own() { "under " a href="/admin/layout/fields" { "Layout" } } @else { "to your Notion trackers" } " and it appears here." }
            @if let Some(t) = said { p .notice role="status" { (t) } }
            @if cards.iter().any(logos::Card::missing) {
                form method="post" action="/admin/logos/fetch" { (csrf(user)) button { "Fetch missing logos" } }
            }
            @for (kind, heading) in [(Kind::Tv, "Television"), (Kind::Movie, "Movies")] {
            h2 .split { (heading) }
            div .logos {
                @for logos::Card { platform: p, slot, logo: l, .. } in cards.iter().filter(|c| c.kind == kind) {
                    @let mine = matches!(l, Logo::Png { custom: true, .. });
                    div .panel {
                        @match l {
                            // The address changes with the picture, so a new logo shows at once instead of when the browser's copy expires.
                            Logo::Png { bytes, .. } => { img src={ (logo_link(slot)) "?v=" (crypto::hash(&B64.encode(bytes)).get(..10).unwrap_or_default()) } alt="" width="72" height="72"; }
                            Logo::Emoji { .. } => { span .ph { "Notion emoji" } }
                            Logo::None => { span .ph { @if p == OTHER { "Varies" } @else { "None yet" } } }
                        }
                        strong { (p) }
                        @if mine { small { "Custom" } }
                        details {
                            summary { "Change" }
                            form method="post" enctype="multipart/form-data" {
                                (csrf(user))
                                input type="hidden" name="platform" value=(slot);
                                input type="file" name="file" accept="image/png,image/jpeg,image/webp" aria-label={ "New logo for " (p) };
                                button { "Upload" }
                                @if mine { button .quiet name="reset" value="yes" { "Remove custom logo" } }
                            }
                        }
                    }
                }
            }
            }
        },
    ))
}

/// What a form with files in it sent.
pub struct Upload(HashMap<String, Bytes>);

impl Upload {
    pub async fn read(mut form: Multipart) -> Res<Self> {
        let broken = |e: axum::extract::multipart::MultipartError| Fail::bad("The upload was too large or incomplete. The limit is 3 MB.").detail(e);
        let mut parts = HashMap::new();
        while let Some(part) = form.next_field().await.map_err(broken)? {
            let name = part.name().unwrap_or_default().to_string();
            parts.insert(name, part.bytes().await.map_err(broken)?);
        }
        Ok(Self(parts))
    }

    pub fn text(&self, name: &str) -> String {
        self.0.get(name).map(|b| String::from_utf8_lossy(b).trim().to_string()).unwrap_or_default()
    }

    /// Empty if none was chosen.
    pub fn file(&mut self, name: &str) -> Bytes {
        self.0.remove(name).unwrap_or_default()
    }
}

pub async fn change_logo(State(app): AppState, user: User, headers: HeaderMap, form: Multipart) -> Res<Redirect> {
    let mut sent = Upload::read(form).await?;
    check_csrf(&app, &headers, &user, &sent.text("csrf"))?;
    if !user.editor {
        return Err(only_editors());
    }
    let file = sent.file("file");
    app.change_logo(&user, &sent.text("platform"), sent.text("reset").is_empty().then_some(&file)).await?;
    Ok(Redirect::to("/admin/logos"))
}

// ---- API keys ----

pub async fn keys(State(app): AppState, Editor(user): Editor) -> Res<Html<String>> {
    keys_page(&app, &user, None).await
}

/// What to paste to an assistant along with a request. The API's own description has the details.
fn briefing(app: &App, key: &str) -> String {
    format!(
        "You can use {} for me. It adds shows and movies to our tracker.\n\
         Instructions: {} (read the description at the top first)\n\
         Send this header with every request: Authorization: Bearer {key}\n\
         Keep the key private, and don't put it in anything you write or publish.",
        crate::brand::current().look.name,
        app.cfg.link("/api/openapi.json")
    )
}

async fn keys_page(app: &App, user: &User, fresh: Option<&str>) -> Res<Html<String>> {
    let mut rows = app
        .db()
        .rows(
            "SELECT k.id, k.user_id, k.name, k.created, k.expires, k.used, k.access, u.name AS owner FROM api_keys k JOIN users u ON u.id = k.user_id ORDER BY k.created DESC",
            &[],
        )
        .await?;
    rows.retain(|r| user.admin || text(r, "user_id") == user.id);
    Ok(page(
        user,
        "API keys",
        "/admin/keys",
        html! {
            h1 { "API keys" }
            p .soft { "For scripts and AI assistants. A key works as you, so what it does is recorded under your name. " @if !user.admin { "It can add, edit and remove titles, and manage trackers and logos. " } "The API describes itself at " a href="/api/openapi.json" { "/api/openapi.json" } "." " An app that only sends titles in needs a " a href="/admin/webhooks" { "webhook" } " instead." }
            @if let Some(k) = fresh {
                div .notice role="status" {
                    p { "Copy this key now. It won't be shown again." }
                    code .secret { (k) }
                    p { "Or give your assistant this message, which has the key in it, and then tell it what to add:" }
                    code .secret.message { (briefing(app, k)) }
                }
            }
            form .inline.panel method="post" {
                (csrf(user))
                label .field { span { "What is it for?" } input name="name" required maxlength="80"; }
                label .field.short { span { "Works for" } select name="days" { option value="30" { "30 days" } option value="90" { "90 days" } option value="365" { "1 year" } } }
                @if user.admin {
                    label .field { span { "Access" } select name="access" {
                        option value="standard" { "Standard: titles, trackers and logos" }
                        option value="full" { "Full: also people, keys and settings" }
                    } }
                }
                button .main name="do" value="add" { "Create key" }
            }
            p .soft {
                "Anyone who has the key can use it, so revoke it when you're done. A key also stops working if its owner goes " (KEY_OWNER_LIMIT / 86400) " days without signing in."
                @if user.admin { " A full key can even add administrators, so keep those short-lived." }
            }
            @if !rows.is_empty() {
                ul .list.panel {
                    @for r in &rows {
                        li .row {
                            span .what { strong { (text(r, "name")) } small { @if user.admin { (text(r, "owner")) " · " } "last used " (date(int(r, "used"))) } }
                            @if text(r, "access") == "full" { span .tag { "Full access" } }
                            span .tag { @if int(r, "expires") < now() { "Expired" } @else { "Until " (date(int(r, "expires")).get(..10).unwrap_or_default()) } }
                            (row_button(user, "/admin/keys", "revoke", &text(r, "id"), "Revoke"))
                        }
                    }
                }
            }
        },
    ))
}

pub async fn change_keys(State(app): AppState, s: Submitted) -> Res<Response> {
    if s.form.get("do") == "revoke" {
        app.revoke_key(&s.user, s.form.get("id")).await?;
        return Ok(Redirect::to("/admin/keys").into_response());
    }
    let key = app.new_key(&s.user, s.form.get("name"), s.form.get("days").parse().unwrap_or(0), s.form.get("access") == "full").await?;
    Ok(keys_page(&app, &s.user, Some(&key)).await?.into_response())
}

// ---- Settings and storage ----

/// Holds the sealed address of the database chosen in the app. It cannot live in a database,
/// because it is what says which database to open.
pub fn pointer(data_dir: &str) -> String {
    format!("{data_dir}/database.sealed")
}

pub async fn settings(State(app): AppState, a: Admin) -> Res<Html<String>> {
    let bucket = app.bucket().await?;
    let public = app.setting("browse_public").await?.as_deref() != Some("no");
    let count = |place: &'static str| {
        let app = app.clone();
        async move { Ok::<_, Fail>(app.db().rows("SELECT id FROM pictures WHERE place = ?", vals![place]).await?.len()) }
    };
    let (in_db, in_s3) = (count("database").await?, count("s3").await?);
    let mut secrets = vec![];
    for (name, label, help) in
        [("notion_token", "Notion key", "From your Notion connection's settings."), ("tmdb_key", "TMDB key", "The long “API Read Access Token”, not the short API key.")]
    {
        secrets.push((name, label, help, app.pinned(name).is_some(), app.setting(name).await?.is_some()));
    }
    Ok(page(
        &a.0,
        "Settings",
        "/admin/settings",
        html! {
            h1 { "Settings" }
            section .panel {
                h2 { "Keys" }
                p .soft { "Saved keys are encrypted and never shown again." }
                @for (name, label, help, pinned, set) in &secrets {
                    form .inline method="post" {
                        (csrf(&a.0))
                        label .field { span { (label) }
                            input type="password" name="value" autocomplete="off" required maxlength="500" disabled[*pinned] placeholder=(if *set { "Saved. Enter a new one to replace it." } else { "Not set" });
                            em .hint { @if *pinned { "Set by the server's configuration, so it can't be changed here." } @else { (help) } }
                        }
                        @if !pinned { button name="do" value=(name) { "Save" } }
                    }
                }
            }
            section .panel {
                h2 { "Titles" small { @if app.own() { "In this app" } @else { "In Notion" } } }
                    form .inline method="post" {
                        (csrf(&a.0))
                        label .field { span { "Who can open Browse" } select name="value" { option value="yes" { "Everyone" } option value="no" selected[!public] { "Only people who sign in" } } }
                        button name="do" value="browse_public" { "Save" }
                    }
                    form .inline method="post" {
                        (csrf(&a.0))
                        label .field { span { "Suggest a title" }
                            select name="value" { option value="yes" { "On" } option value="no" selected[!crate::suggest::is_open()] { "Off" } }
                            em .hint { "Lets everyone who can open Browse suggest titles. They wait under " a href="/requests" { "Requests" } " until an editor decides." }
                        }
                        button name="do" value="suggestions" { "Save" }
                    }
                    form .inline method="post" {
                        (csrf(&a.0))
                        label .field { span { "Weeks start on" }
                            select name="value" { @for (n, d) in crate::dates::WEEK_DAYS.iter().enumerate() { option value=(d) selected[n as i8 == crate::dates::week_start().to_monday_zero_offset()] { (d[..1].to_uppercase()) (d[1..]) } } }
                            em .hint { "Where timelines have the line for each week." }
                        }
                        button name="do" value="week_start" { "Save" }
                    }
                @if app.own() {
                    p .soft { "Single fields can be hidden from visitors under " a href="/admin/layout/fields" { "Layout" } "." }
                } @else { p { "Visitors see every field, up to a few minutes behind Notion. Hiding fields, Layout and TMDB updates start working once titles are kept in this app. Notion can stay in use: changes go both ways until you turn it off." } }
                p { a .button href="/admin/titles" { @if app.own() { "Where titles live" } @else { "Keep titles in this app" } } }
            }
            section .panel {
                h2 { "Pictures" small { @if bucket.is_some() { "S3 storage" } @else { "In the database" } } }
                @if let Some(b) = &bucket { p { "New artwork and logos go to the bucket “" (b.bucket) "” at " (b.endpoint) "." } }
                p { (in_db) " in the database, " (in_s3) " in S3 storage." }
                @if app.cfg.bucket.is_some() { p .soft { "The storage is set by the server's configuration." } }
                @else {
                    details open[bucket.is_none()] {
                        summary { @if bucket.is_some() { "Use different storage" } @else { "Set up S3 storage" } }
                        p .soft { "Works with Garage, Cloudflare R2, MinIO, AWS and others. The bucket can stay private. Everything here is encrypted, and tried out before it is saved." }
                        form method="post" {
                            (csrf(&a.0))
                            div .grid {
                                label .field.wide { span { "Address" } input type="url" name="endpoint" required maxlength="300" placeholder="http://garage:3900"; }
                                label .field { span { "Bucket" } input name="bucket" required maxlength="100"; }
                                label .field { span { "Region" } input name="region" required maxlength="60" placeholder="garage"; em .hint { "“garage” for Garage, “auto” for R2." } }
                                label .field { span { "Access key ID" } input name="key" required maxlength="200" autocomplete="off"; em .hint { "The ID, not the name you gave the key." } }
                                label .field { span { "Secret access key" } input type="password" name="secret" required maxlength="300" autocomplete="off"; }
                            }
                            button name="do" value="s3" { "Check and save" }
                        }
                    }
                }
                @if bucket.is_some() {
                    div .actions {
                        @if in_db > 0 { form method="post" { (csrf(&a.0)) button name="do" value="pictures-out" { "Move " (in_db) " from the database to S3" } } }
                        @if in_s3 > 0 { form method="post" { (csrf(&a.0)) button .quiet name="do" value="pictures-in" { "Bring them back into the database" } } }
                    }
                }
            }
            section .panel {
                h2 { "Storage" small { (app.db().engine) } }
                p { @if app.own() { "Everything except pictures is kept here." } @else { "The app keeps its people, keys, custom logos and activity here. Titles are in Notion." } }
                @if app.cfg.database_url.is_some() {
                    p .soft { "The database is set by the server's configuration. You can copy everything to a new one here, then update DATABASE_URL to start using it." }
                } @else {
                    p .soft { "To move, enter the address of an empty MySQL, MariaDB or PostgreSQL database. Everything is copied first, then the app switches over. The old database is left as it was." }
                }
                form .inline method="post" {
                    (csrf(&a.0))
                    label .field { span { "New database address" }
                        input type="password" name="url" autocomplete="off" required maxlength="500" placeholder="postgres://user:password@host/name";
                        em .hint { "For a database outside your own network, add ?sslmode=verify-full (PostgreSQL) or ?ssl-mode=VERIFY_IDENTITY (MySQL, MariaDB)." }
                    }
                    button name="do" value="move" { @if app.cfg.database_url.is_some() { "Copy" } @else { "Copy and switch" } }
                }
                @if app.cfg.database_url.is_none() && app.db().engine != "SQLite" {
                    form method="post" { (csrf(&a.0)) button .quiet name="do" value="local" { "Move back to a local file" } }
                }
            }
        },
    ))
}

pub async fn change_settings(State(app): AppState, s: Submitted) -> Res<Response> {
    let s = s.admin()?;
    let url = match s.form.get("do") {
        "s3" => {
            let get = |n: &str| s.form.get(n).to_string();
            app.set_bucket(&s.user, Bucket { endpoint: get("endpoint"), bucket: get("bucket"), region: get("region"), key: get("key"), secret: get("secret") }).await?;
            return Ok(Redirect::to("/admin/settings").into_response());
        }
        way @ ("pictures-out" | "pictures-in") => {
            let n = app.move_pictures(way == "pictures-out").await?;
            app.record(&s.user.name, &format!("Moved {n} pictures {}", if way == "pictures-out" { "to S3 storage" } else { "into the database" })).await;
            return Ok(Redirect::to("/admin/settings").into_response());
        }
        name @ ("notion_token" | "tmdb_key" | "browse_public" | "suggestions" | "week_start") => {
            app.change_setting(&s.user, name, s.form.get("value")).await?;
            return Ok(Redirect::to("/admin/settings").into_response());
        }
        "move" => Some(s.form.get("url")),
        "local" => None,
        _ => return Err(Fail::bad("The form was not understood.")),
    };
    let Moved { copied, engine, switched } = app.move_storage(&s.user, url).await?;
    Ok(page(
        &s.user,
        "Storage",
        "/admin/settings",
        html! {
            h1 { "Everything was copied" }
            div .panel {
                p { (copied) " records are now in " (engine) "." }
                @if !switched { p { "To start using it, set DATABASE_URL to the new address and restart the app. Changes made before then stay in the old database." } }
                @else { p { "The app is using it now." } }
                a .button href="/admin/settings" { "Back to settings" }
            }
        },
    )
    .into_response())
}
