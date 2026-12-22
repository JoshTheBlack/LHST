# Lorehounds Show Tracker

Search TMDB, check the details, and add a show or movie to the Lorehounds' Notion tracker.

- Sign-in through any OpenID Connect provider, limited to people on the app's own list.
- Every tracker field can be edited, with a preview before anything is sent.
- Browse every view of the tracker without leaving the app. Views are read from Notion, so changes made there show up here.
- Edit a title's fields, artwork and trailers in place, or move it to Notion's trash.
- Stores only people, keys, custom logos and activity. Shows live in Notion.
- SQLite by default; MySQL, MariaDB and PostgreSQL are supported, with a copy-and-switch option in Settings.
- Each title goes to the tracker for the year it starts, with guided setup when a new year's tracker is needed.
- No JavaScript. The container holds one static binary and runs as a non-root user.

## Run it

1. Copy `.env.example` to `.env` and fill it in.
2. In your sign-in provider, create a confidential client with:
   - Redirect address: `https://<your address>/auth/callback`
   - Back-channel logout address: `https://<your address>/auth/backchannel-logout`
   - After sign-out address: `https://<your address>/login`
   - Scopes: `openid email profile offline_access`
3. Start it with `docker compose up -d` behind a reverse proxy that handles HTTPS. It listens on port 8080.
4. Sign in as one of the `ADMIN_EMAILS`, then connect a tracker under **Trackers**.

## Invitations

Administrators can invite people who have no account with the sign-in provider yet. This is optional and works with Authentik and Pocket ID; see the `INVITE_` settings in `.env.example`. With any other provider, create the account there first.

- Give the app a key that can create invitations and nothing more. It stays on the server.
- The provider decides what a new account may do, so check that its other applications are closed to guests.
- In Authentik, the enrollment flow should only create new external users, add them to one group, and refuse addresses that already have an account.

## API

Editors and administrators can create a key under **API keys**. The page also gives a message to paste to an AI assistant, which can then add titles from a plain request. To use a key yourself, send it as `Authorization: Bearer <key>`. The API is described at `/api/openapi.json`, which is generated from the code, and can do everything the pages can.

- A standard key covers titles, trackers, setting up a new year, and logos.
- A full key, which only administrators can create, also covers people, invitations, keys, settings, storage and activity. Anyone holding one can add administrators, so keep it short-lived.
- Either kind works as the person who made it, and stops working if they are removed.

To replace a logo: `curl -X PUT -H "Authorization: Bearer $KEY" --data-binary @logo.png https://<your address>/api/v1/logos/Netflix`

## Develop

`docker build --build-arg FEATURES=dev-login -t showtracker-dev .` builds a version that signs you in automatically. Never expose it. Published images are built without it.

This product uses the TMDB API but is not endorsed or certified by TMDB.

## License

The code is available under the MIT license. That does not cover the Lorehounds' artwork in `assets/`, which belongs to them.

Streaming and studio logos aren't part of this project. The app fetches them from TMDB, or you can upload your own.
