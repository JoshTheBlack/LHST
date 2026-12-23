//! Invitations that let a new person create their account at the sign-in provider.
//!
//! OpenID Connect has no standard for this, so each provider needs its own calls. Everything else
//! in the app only knows how to create and cancel an invitation.

use crate::{
    App,
    auth::now,
    crypto,
    db::{int, text},
    error::{Fail, Res},
    tmdb::s,
    vals,
};
use reqwest::Method;
use serde_json::{Value, json};
use url::Url;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Provider {
    Authentik,
    PocketId,
}

impl Provider {
    pub fn parse(name: &str) -> Option<Self> {
        match name.to_lowercase().as_str() {
            "authentik" => Some(Self::Authentik),
            "pocket-id" | "pocketid" | "pocket_id" => Some(Self::PocketId),
            _ => None,
        }
    }
}

pub struct Settings {
    pub provider: Provider,
    pub url: Url,
    pub token: String,
    pub days: i64,
    /// Authentik: the enrollment flow's name in web addresses, and its ID.
    pub flow: String,
    pub flow_id: String,
    /// Pocket ID: the groups a new account joins.
    pub groups: Vec<String>,
}

pub struct Invited {
    pub link: String,
    pub expires: i64,
    pub emailed: bool,
    /// Something the administrator should know, although the invitation itself works.
    pub warning: Option<String>,
}

/// What the provider needs to cancel an invitation, and the part of the link only the guest should see.
struct Made {
    id: String,
    secret: String,
}

impl Settings {
    fn link(&self, secret: &str) -> String {
        let base = self.url.as_str().trim_end_matches('/');
        match self.provider {
            Provider::Authentik => format!("{base}/if/flow/{}/?itoken={secret}", self.flow),
            Provider::PocketId => format!("{base}/st/{secret}"),
        }
    }

    /// Path and body that create an invitation.
    fn create(&self, email: &str, expires: i64, send: bool) -> (&'static str, Value) {
        match self.provider {
            Provider::Authentik => (
                "api/v3/stages/invitation/invitations/",
                json!({
                    // The name shows up in Authentik's lists, so it doesn't carry the address.
                    "name": format!("showtracker-{}", crypto::id()),
                    "flow": self.flow_id,
                    "single_use": true,
                    "expires": jiff::Timestamp::from_second(expires).map(|t| t.to_string()).unwrap_or_default(),
                    "fixed_data": {"email": email, "username": email},
                }),
            ),
            Provider::PocketId => {
                let mut body = json!({"ttl": format!("{}h", self.days * 24), "usageLimit": 1, "userGroupIds": self.groups});
                if send {
                    body["email"] = json!(email);
                }
                ("api/admin/signup-tokens", body)
            }
        }
    }

    fn read(&self, v: &Value) -> Option<Made> {
        let safe = |v: &Value| s(v).filter(|t| t.len() <= 200 && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        match self.provider {
            Provider::Authentik => safe(&v["pk"]).map(|id| Made { secret: id.clone(), id }),
            Provider::PocketId => Some(Made { id: safe(&v["id"])?, secret: safe(&v["token"])? }),
        }
    }
}

impl App {
    async fn invite_call(&self, i: &Settings, method: Method, path: &str, body: Option<Value>) -> Res<Value> {
        let mut r = self.http.request(method, format!("{}/{path}", i.url.as_str().trim_end_matches('/')));
        r = match i.provider {
            Provider::Authentik => r.bearer_auth(&i.token),
            Provider::PocketId => r.header("X-API-Key", &i.token),
        };
        if let Some(b) = body {
            r = r.json(&b);
        }
        let r = r.send().await.map_err(|e| Fail::service("The sign-in provider isn't answering.").detail(crate::error::cause(e)))?;
        let (status, wait) = (r.status().as_u16(), crate::error::wait(r.headers()));
        if (200..300).contains(&status) {
            return Ok(r.json().await.unwrap_or_default());
        }
        // The answer explains what is misconfigured, which belongs in the log rather than on the page.
        let why: String = r.text().await.unwrap_or_default().chars().take(300).collect();
        Err(match status {
            404 => Fail::new(404, "The sign-in provider couldn't find that invitation."),
            401 | 403 => Fail::service("The sign-in provider refused the app's invitation key."),
            429 => Fail::busy(wait, "The sign-in provider is busy. Please try again in a minute."),
            _ => Fail::service("The sign-in provider didn't accept the invitation."),
        }
        .detail(format!("{status} {why}")))
    }

    /// Invites someone on the list who hasn't signed in yet. Any earlier invitation stops working.
    pub async fn invite(&self, user_id: &str, send: bool) -> Res<Invited> {
        let Some(i) = &self.cfg.invites else { return Err(Fail::bad("Invitations aren't set up.")) };
        // One at a time, so a double click can't leave a second link that nobody knows about.
        let _turn = self.inviting.lock().await;
        let who = self.db().row("SELECT email, ident FROM users WHERE id = ?", vals![user_id]).await?;
        let who = who.ok_or_else(|| Fail::bad("That person is no longer on the list."))?;
        if !text(&who, "ident").starts_with("new:") {
            return Err(Fail::bad("They've already signed in, so they don't need an invitation."));
        }
        let email = text(&who, "email");
        self.cancel_invite(user_id).await?;

        let expires = now() + i.days * 86400;
        let (path, body) = i.create(&email, expires, send);
        let answer = self.invite_call(i, Method::POST, path, Some(body)).await?;
        let made = i.read(&answer).ok_or_else(|| Fail::service("The sign-in provider's answer couldn't be read."))?;
        // Sealed because in Authentik this ID is also the secret in the link.
        let saved = self.db().run("INSERT INTO invites (user_id, remote, expires) VALUES (?, ?, ?)", vals![user_id, self.vault.seal("invite", &made.id), expires]).await;
        if let Err(f) = saved {
            self.delete_remote(i, &made.id).await?;
            return Err(f);
        }
        let (mut emailed, mut warning) = (send, None);
        if send && i.provider == Provider::Authentik {
            let to = json!({"email_addresses": [email]});
            if let Err(f) = self.invite_call(i, Method::POST, &format!("api/v3/stages/invitation/invitations/{}/send_email/", made.id), Some(to)).await {
                f.log();
                (emailed, warning) = (false, Some("The invitation works, but it couldn't be emailed. Please send the link yourself.".into()));
            }
        }
        Ok(Invited { link: i.link(&made.secret), expires, emailed, warning })
    }

    async fn delete_remote(&self, i: &Settings, id: &str) -> Res<()> {
        let path = match i.provider {
            Provider::Authentik => format!("api/v3/stages/invitation/invitations/{id}/"),
            Provider::PocketId => format!("api/admin/signup-tokens/{id}"),
        };
        match self.invite_call(i, Method::DELETE, &path, None).await {
            // Used and expired invitations are already gone.
            Err(f) if f.status == 404 => Ok(()),
            r => r.map(drop),
        }
    }

    /// Cancels someone's invitation, if they have one.
    pub async fn cancel_invite(&self, user_id: &str) -> Res<()> {
        let db = self.db();
        let Some(row) = db.row("SELECT remote, expires FROM invites WHERE user_id = ?", vals![user_id]).await? else { return Ok(()) };
        if int(&row, "expires") > now()
            && let (Some(i), Some(id)) = (&self.cfg.invites, self.vault.open("invite", &text(&row, "remote")))
        {
            self.delete_remote(i, &id).await?;
        }
        db.run("DELETE FROM invites WHERE user_id = ?", vals![user_id]).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(provider: Provider) -> Settings {
        Settings { provider, url: "https://login.test/".parse().unwrap(), token: "t".into(), days: 3, flow: "join".into(), flow_id: "f1".into(), groups: vec!["g1".into()] }
    }

    #[test]
    fn authentik_invitations_are_single_use_and_fix_the_address() {
        let i = settings(Provider::Authentik);
        let (path, body) = i.create("a@b.test", 1_800_000_000, true);
        assert_eq!(path, "api/v3/stages/invitation/invitations/");
        assert_eq!((&body["single_use"], &body["flow"], &body["expires"]), (&json!(true), &json!("f1"), &json!("2027-01-15T08:00:00Z")));
        assert_eq!(body["fixed_data"], json!({"email": "a@b.test", "username": "a@b.test"}));
        assert!(!body["name"].as_str().unwrap().contains("a@b"));
        let made = i.read(&json!({"pk": "0b5c-1"})).unwrap();
        assert_eq!(i.link(&made.secret), "https://login.test/if/flow/join/?itoken=0b5c-1");
    }

    #[test]
    fn pocket_id_invitations_are_single_use_and_join_the_group() {
        let i = settings(Provider::PocketId);
        let (path, body) = i.create("a@b.test", 0, false);
        assert_eq!(path, "api/admin/signup-tokens");
        assert_eq!(body, json!({"ttl": "72h", "usageLimit": 1, "userGroupIds": ["g1"]}));
        assert_eq!(i.create("a@b.test", 0, true).1["email"], "a@b.test");
        let made = i.read(&json!({"id": "x1", "token": "AbC"})).unwrap();
        assert_eq!((made.id.as_str(), i.link(&made.secret).as_str()), ("x1", "https://login.test/st/AbC"));
    }

    #[test]
    fn odd_answers_never_reach_the_page() {
        assert!(settings(Provider::Authentik).read(&json!({"pk": "x/../y?<b>"})).is_none());
        assert!(settings(Provider::PocketId).read(&json!({"id": "x"})).is_none());
    }
}
