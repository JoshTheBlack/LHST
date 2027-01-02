# Show Tracker

A calendar of shows and movies for a podcast or a group of friends, first made for The Lorehounds. Anyone can browse it. Editors search TMDB, check the details, and add titles.

- Browse opens without signing in, at whatever airs next. A box filters it as you type, by title, season or tags such as the platform. Dates appear the way each visitor writes them, and known air times in their own time zone. It can be limited to people who sign in.
- Views, the title page and the fields are all arranged in the app, by dragging, with a live preview.
- Titles are compared with TMDB every day. Changes wait for an editor to accept them, field by field.
- Shows are listed in every year they air in. An editor can choose the years by hand.
- Titles TMDB doesn't have can be added by hand. TMDB is searched for them every week.
- Every field can be edited in place, with a trash to undo mistakes.
- A show that runs into the next year is listed in both, as one title. A year's tracker is added when the first title needs it.
- A title without artwork shows its poster or its platform's logo until someone picks some.
- Sign-in through any OpenID Connect provider, limited to people on the app's own list.
- SQLite by default; MySQL, MariaDB and PostgreSQL are supported, with a copy-and-switch option in Settings. Pictures can go to any S3 storage.
- Everything can be copied over from a Notion tracker, which is then kept in step until you turn it off.
- Other apps can ask for titles through a webhook. An editor adds or dismisses each one.
- The name, logo, icon and colors are your own, on a dark or a light background, with a live preview.
- The container holds one static binary and runs as a non-root user. The only scripts are one small file and a copy of [SortableJS](https://github.com/SortableJS/Sortable) kept in this repository. Nothing is loaded from elsewhere.

## Run it

1. Copy `.env.example` to `.env` and fill it in.
2. In your sign-in provider, create a confidential client with:
   - Redirect address: `https://<your address>/auth/callback`
   - Back-channel logout address: `https://<your address>/auth/backchannel-logout`
   - After sign-out address: `https://<your address>/login`
   - Scopes: `openid email profile offline_access`
3. Start it with `docker compose up -d` behind a reverse proxy that handles HTTPS. It listens on port 8080.
4. Sign in as one of the `ADMIN_EMAILS`, add a TMDB key under **Settings**, then add the first year under **Trackers**. Give it your own name, logo and colors under **Branding**.

## Picture storage

Uploaded artwork, which can be added next to TMDB's when adding or editing a title, and logos are kept in the database until S3 storage is set up, under **Settings → Pictures** or with the `S3_` settings in `.env.example`. The bucket can stay private, because the app passes the pictures on. Pictures already in the database can be moved with one button. Artwork picked from TMDB is linked, not copied.

**Garage**, on the same Docker network as the app:

```sh
garage bucket create showtracker
garage key create showtracker
garage bucket allow --read --write showtracker --key showtracker
```

Then use the address `http://garage:3900`, the region `garage` (whatever `s3_region` is in Garage's configuration), and the key and secret that were printed.

**Cloudflare R2**: create a bucket and an API token limited to it, with permission to read and write objects. The address is `https://<account id>.r2.cloudflarestorage.com` and the region is `auto`.

To change from one to the other, bring the pictures back into the database, set up the new storage, and move them out again.

## Moving from Notion

An installation that has been using Notion trackers goes on doing so until an administrator switches it. Browse is open to everyone either way, unless it's limited under **Settings**. While titles are in Notion, visitors see every field, up to a few minutes late.

1. Go to **Settings → Keep titles in this app** and copy everything. This only reads from Notion, and can be repeated.
2. Read the notes it gives you, then switch.
3. Make changes in the app from then on. They reach Notion within a minute, and changes made in Notion arrive within a few minutes. If the same field changed in both, the app's version stays. The same page lists anything Notion hasn't accepted, and can switch back to working in Notion.
4. Once you're finished with Notion, turn it off on that page. The app sends what is still waiting, then deletes its Notion key. This can't be undone. If the key is in `.env`, remove it there too.

What is kept in step: titles, their fields, artwork and videos, and removing or restoring them. A show listed in two years has a page in each tracker, and both get every change. Text on a title's page is only copied from Notion. Until Notion is turned off, a new year has to be set up by hand. Logos, views, the page layout, new fields, looked-up air times and years started in the app stay in the app.

## Invitations

Administrators can invite people who have no account with the sign-in provider yet. This is optional and works with Authentik and Pocket ID; see the `INVITE_` settings in `.env.example`. With any other provider, create the account there first.

- Give the app a key that can create invitations and nothing more. It stays on the server.
- The provider decides what a new account may do, so check that its other applications are closed to guests.
- In Authentik, the enrollment flow should only create new external users, add them to one group, and refuse addresses that already have an account.

## API

Editors and administrators can create a key under **API keys**. The page also gives a message to paste to an AI assistant, which can then add titles from a plain request. To use a key yourself, send it as `Authorization: Bearer <key>`. The API is described at `/api/openapi.json`, which is generated from the code, and can do everything the pages can.

- A standard key covers titles, requests, webhooks, updates from TMDB, views, fields, years and logos.
- A full key, which only administrators can create, also covers people, invitations, keys, settings, branding, storage, copying from Notion, emptying the trash and activity. Anyone holding one can add administrators, so keep it short-lived.
- Either kind works as the person who made it, and stops working if they are removed.

To replace a logo: `curl -X PUT -H "Authorization: Bearer $KEY" --data-binary @logo.png https://<your address>/api/v1/logos/Netflix`

## Webhooks

An editor or administrator makes them under **Manage → Webhooks**.

**Outgoing** ones tell a Discord channel, or any app that takes JSON, when a title is added, edited or updated from TMDB, and when an update or a request is waiting for an editor. Once a week, on a day and at a time of your choosing, they can also list what starts in the next seven days. In Discord, titles look like their cards on the tracker. They are sent as pictures, or as links that Discord previews, which needs a tracker that is open to visitors. A week with more than five titles always gets pictures, because Discord previews no more than that. Links to titles that people paste into chats get the same preview, and **Discord Link** on a title's page copies one with the title's name. **Share** copies the plain address. Each has its own choice of these and its own texts, so new titles can go to a public channel and what needs a decision to a private one. Each can also be limited to shows or movies, to send those to different channels. In Discord, make a webhook under the channel's settings → Integrations → Webhooks and paste its address. Messages contain only what visitors may see, go out after half a minute, and are tried for a day if the other side can't be reached. Addresses are encrypted.

**Incoming** ones let another app ask for titles, such as a calendar in which someone marks a show as watching. Paste the webhook's address into that app. What it sends waits under **Requests**, and only gets on a tracker when an editor adds it. The address can do nothing else. Visitors can add to the same list with **Suggest a title**, which searches TMDB and sends nothing but the title and, if they like, a name. Each visitor can send ten an hour, and an administrator can turn it off under **Settings**.

The other app posts one JSON object. `title` and `type` (`show` or `movie`) are enough, and `tmdb_id` and `season` make the match exact:

```sh
curl -H "Content-Type: application/json" -d '{"title": "Silo", "type": "show", "season": 2, "tmdb_id": 125988, "person": "Sam"}' https://<your address>/hooks/<secret>
```

All the fields and answers are described at `/api/openapi.json`. If something in front of the app asks people to sign in, it has to let `/hooks/` through. The secret is part of the address, so it also ends up in that server's access log if it keeps one.

## Develop

`docker build --build-arg FEATURES=dev-login -t showtracker-dev .` builds a version that signs you in automatically. Never expose it. Published images are built without it.

This product uses the TMDB API but is not endorsed or certified by TMDB. Air times come from [TVmaze](https://www.tvmaze.com), under CC BY-SA.

## License

The code is available under the MIT license, as is SortableJS in `assets/vendor/`. The Inter font there, cut down to European letters, is under the SIL Open Font License.

Streaming and studio logos aren't part of this project. The app fetches them from TMDB, or you can upload your own.
