"""Sign-in, revocation and access tests against a running container, using a fake provider.

Usage: python tests/signin.py <app address> <sql command...>
The app must use OIDC_ISSUER=http://host.docker.internal:47913, OIDC_CLIENT_ID=app,
OIDC_CLIENT_SECRET=s3cret and ADMIN_EMAILS=admin@example.com with an empty database.
To test invitations too, set INVITES=authentik or INVITES=pocket-id here, and give the app the same
INVITE_PROVIDER with INVITE_URL=http://host.docker.internal:47913, INVITE_TOKEN=inv1te, INVITE_FLOW=join,
INVITE_FLOW_ID=f10w and INVITE_GROUP_IDS=gr0up.
Give the app PRIVATE_WEBHOOKS=true as well, because the stand-in for Discord is on this computer.
The SQL command receives one statement as its last argument; it is used to age sessions.
"""
import base64, datetime, email, hashlib, json, os, re, struct, subprocess, sys, threading, time, uuid, zlib
from html import unescape
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

import jwt, requests
from cryptography.hazmat.primitives.asymmetric import rsa

APP, SQL = sys.argv[1], sys.argv[2:]
# Another port lets several of these runs work side by side, each with its own app.
PORT = int(os.environ.get("PROVIDER_PORT", 47913))
ISS = f"http://host.docker.internal:{PORT}"
KEY, ROGUE = (rsa.generate_private_key(65537, 2048) for _ in range(2))
codes, people, tokens, refreshes = {}, {}, {}, {}
INVITES = os.environ.get("INVITES")
invites, mailed, broken = {}, [], set()
posted, answers = [], {}
# The app allows each person 240 requests in a clock minute, and most of these are made as the same administrator.
spent, paced, plain_send = [0, 0], True, requests.Session.send
def pace(self, *a, **k):
    if "/hooks/" in a[0].url: return plain_send(self, *a, **k)
    minute = int(time.time() // 60)
    if spent[0] != minute: spent[:] = [minute, 0]
    spent[1] += 1
    if paced and spent[1] > 200 and threading.current_thread() is threading.main_thread():
        time.sleep(61 - time.time() % 60); spent[:] = [int(time.time() // 60), 1]
    return plain_send(self, *a, **k)
requests.Session.send = pace
EVENT = {"http://schemas.openid.net/event/backchannel-logout": {}}


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *a): pass

    def reply(self, code, body):
        b = b"" if code == 204 else json.dumps(body).encode()
        self.send_response(code); self.send_header("Content-Type", "application/json"); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)

    def do_GET(self):
        if self.path.startswith("/.well-known"):
            return self.reply(200, {"issuer": ISS, "authorization_endpoint": ISS + "/authorize", "token_endpoint": ISS + "/token", "jwks_uri": ISS + "/jwks", "userinfo_endpoint": ISS + "/userinfo",
                                    "end_session_endpoint": ISS + "/end", "scopes_supported": ["openid", "offline_access"]})
        if self.path == "/jwks":
            k = json.loads(jwt.algorithms.RSAAlgorithm.to_jwk(KEY.public_key())); k.update(kid="k1", use="sig", alg="RS256")
            return self.reply(200, {"keys": [k]})
        sub = tokens.get(self.headers.get("Authorization", "")[7:])
        self.reply(200, {"sub": sub}) if sub and people[sub]["active"] else self.reply(401, {})

    def invite(self, body=None):
        """Stands in for the invitation calls of Authentik and Pocket ID."""
        ak = INVITES == "authentik"
        if (self.headers.get("Authorization") != "Bearer inv1te") if ak else (self.headers.get("X-API-Key") != "inv1te"): return self.reply(403, {})
        root = "/api/v3/stages/invitation/invitations/" if ak else "/api/admin/signup-tokens"
        if not self.path.startswith(root): return self.reply(404, {})
        rest = self.path[len(root):].strip("/")
        if self.command in broken or (rest.endswith("send_email") and "mail" in broken): return self.reply(500, {"detail": "secret detail"})
        if self.command == "DELETE":
            return self.reply(204, {}) if invites.pop(rest, None) else self.reply(404, {})
        if rest.endswith("/send_email"):
            mailed.append(body["email_addresses"]); return self.reply(204, {})
        i = uuid.uuid4().hex; invites[i] = body
        if ak: return self.reply(201, {"pk": i})
        if "email" in body: mailed.append([body["email"]])
        self.reply(201, {"id": i, "token": "T" + i})

    def do_DELETE(self): self.invite()

    def do_POST(self):
        if self.path.startswith(("/api/webhooks/", "/sink")):
            """Stands in for Discord, and for an app that takes JSON."""
            body, kind = self.rfile.read(int(self.headers["Content-Length"])), self.headers["Content-Type"]
            code = answers.get(self.path, 204)
            files = {}
            if kind.startswith("multipart/"):
                for p in email.message_from_bytes(b"Content-Type: " + kind.encode() + b"\r\n\r\n" + body).get_payload(): files[p.get_param("name", header="content-disposition")] = p.get_payload(decode=True)
                body = files.pop("payload_json")
            if code == 204: posted.append((self.path, json.loads(body), files))
            return self.reply(code, {})
        if self.path.startswith("/api/"): return self.invite(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
        f = {k: v[0] for k, v in parse_qs(self.rfile.read(int(self.headers["Content-Length"])).decode()).items()}
        if self.headers.get("Authorization") != "Basic " + base64.b64encode(b"app:s3cret").decode(): return self.reply(401, {})
        if f["grant_type"] == "refresh_token":
            sub = refreshes.pop(f["refresh_token"], None)
            return self.reply(200, issue(sub)) if sub and people[sub]["active"] else self.reply(400, {"error": "invalid_grant"})
        c = codes.pop(f["code"], None)
        want = base64.urlsafe_b64encode(hashlib.sha256(f["code_verifier"].encode()).digest()).rstrip(b"=").decode()
        if not c or c["challenge"] != want: return self.reply(400, {"error": "invalid_grant"})
        self.reply(200, {**issue(c["sub"]), "id_token": c["id_token"]})


def issue(sub):
    a, r = uuid.uuid4().hex, uuid.uuid4().hex
    tokens[a], refreshes[r] = sub, sub
    return {"access_token": a, "refresh_token": r, "token_type": "Bearer"}


def sign(claims, key=KEY, alg="RS256", kid="k1"):
    return jwt.encode(claims, key, algorithm=alg, headers={"kid": kid})


def login(sub, sid="s1", tamper=None, email=None, verified=True, state=None, session=None, key=KEY, alg="RS256"):
    s = session or requests.Session()
    r = s.get(APP + "/auth/start?next=/admin/people", allow_redirects=False)
    q = {k: v[0] for k, v in parse_qs(urlparse(r.headers["Location"]).query).items()}
    assert q["code_challenge_method"] == "S256" and "offline_access" in q["scope"]
    people.setdefault(sub, {"active": True})
    claims = {"iss": ISS, "aud": "app", "sub": sub, "sid": sid, "nonce": q["nonce"], "iat": time.time(), "exp": time.time() + 300, "email": email or sub + "@example.com", "email_verified": verified, "name": sub}
    claims.update(tamper or {})
    code = uuid.uuid4().hex
    codes[code] = {"sub": sub, "challenge": q["code_challenge"], "id_token": sign(claims, key, alg)}
    r = s.get(APP + "/auth/callback", params={"code": code, "state": state or q["state"]}, allow_redirects=False)
    return s, r


passed = failed = 0
def check(name, ok):
    global passed, failed
    passed, failed = passed + bool(ok), failed + (not ok)
    if not ok: print("FAILED:", name)

def inside(s): return 'action="/logout"' in s.get(APP + "/", allow_redirects=False).text
def token(s, path="/admin/people"): return re.search(r'name="csrf" value="([^"]+)"', s.get(APP + path).text).group(1)
def notice(claims, **k):
    base = {"iss": ISS, "aud": "app", "iat": time.time(), "jti": uuid.uuid4().hex, "events": EVENT}; base.update(claims)
    return requests.post(APP + "/auth/backchannel-logout", data={"logout_token": sign({k: v for k, v in base.items() if v is not None}, **k)}).status_code
def age(seconds): subprocess.run([*SQL, f"UPDATE sessions SET checked = checked - {seconds}"], check=True, capture_output=True)

srv = ThreadingHTTPServer(("127.0.0.1", PORT), Provider); threading.Thread(target=srv.serve_forever, daemon=True).start()

# Nothing is open without signing in
for path in ["/add", "/updates", "/requests", "/admin/webhooks", "/admin/people", "/admin/settings", "/admin/titles", "/admin/trash", "/admin/layout", "/admin/layout/page", "/admin/layout/fields", "/admin/layout/view/x", "/add/movie/1"]:
    check("closed: " + path, requests.get(APP + path, allow_redirects=False).status_code == 303)
for path in ["/api/v1/me", "/api/v1/entries", "/api/v1/search?q=x"]:
    check("closed: " + path, requests.get(APP + path).status_code == 401)
x = requests.get(APP + "/"); check("Browse is open, with nothing to change", x.status_code == 200 and "Sign in" in x.text and 'name="csrf"' not in x.text and "/admin/" not in x.text)
for path in ["/title/" + "a" * 32, "/picture/" + "a" * 40, "/picture/..%2Fusers", "/logo/None"]: check("nothing there for visitors: " + path, requests.get(APP + path, allow_redirects=False).status_code == 404)
for path in ["/updates", "/requests", "/admin/webhooks", "/admin/titles", "/admin/trash", "/admin/layout", "/admin/layout/page/preview", "/title/" + "a" * 32 + "/refresh"]: check("closed to changes: " + path, requests.post(APP + path, data={"do": "own"}, allow_redirects=False).status_code == 303)
check("removing a title is closed", requests.post(APP + "/title/" + "a" * 32, allow_redirects=False).status_code == 303)
check("save is closed", requests.post(APP + "/save", data={}, allow_redirects=False).status_code == 303)

# Forged and broken sign-ins
bad = {"wrong nonce": {"tamper": {"nonce": "x"}}, "wrong audience": {"tamper": {"aud": "other"}}, "wrong issuer": {"tamper": {"iss": "http://evil"}}, "expired": {"tamper": {"exp": time.time() - 900}},
       "wrong state": {"state": "x"}, "unknown signer": {"key": ROGUE}, "secret-signed token": {"key": "s3cret", "alg": "HS256"}, "unverified email": {"verified": False}}
for name, args in bad.items():
    s, r = login("admin", **args)
    check("refused: " + name, r.status_code >= 400 and not inside(s))
s, r = login("stranger"); check("refused: not on the list", r.status_code == 403 and not inside(s))

# MySQL and MariaDB take an accented letter for the plain one, so this must not rest on what the database finds.
s, r = login("lookalike", email="\u00e4dmin@example.com"); check("a look-alike email can't take an invitation", r.status_code == 403 and not inside(s))

# A real sign-in
a, r = login("admin")
check("sign-in works", r.status_code == 303 and r.headers["Location"] == "/admin/people" and inside(a))
check("cookie is protected", "HttpOnly" in r.headers["Set-Cookie"] and "SameSite=Lax" in r.headers["Set-Cookie"])
s, r = login("impostor", email="admin@example.com"); check("a second account can't take over an email", r.status_code == 403)
h = a.get(APP + "/").headers; csp = h["Content-Security-Policy"]
check("only the app's own scripts can run", "default-src 'none'" in csp and "script-src 'self';" in csp and "unsafe" not in csp and "<script>" not in a.get(APP + "/").text)
check("off-site return refused", "evil" not in requests.get(APP + "/login?next=//evil.test").text)

# Cross-site requests and roles
post = lambda s, path, **d: s.post(APP + path, data=d, allow_redirects=False)
check("form without token refused", post(a, "/admin/people", do="add", email="x@example.com").status_code == 403)
t = token(a)
check("other origin refused", a.post(APP + "/admin/people", data={"csrf": t, "do": "add", "email": "x@example.com"}, headers={"Origin": "https://evil.test"}).status_code == 403)
r = a.post(APP + "/admin/people", data={"csrf": t, "do": "add", "email": "x@example.com"}, headers={"Origin": "http://other.test"}); check("a wrong address is explained", r.status_code == 403 and "open at " + APP in r.text)
check("person added", post(a, "/admin/people", csrf=t, do="add", email="Ed@Example.com", role="editor").status_code == 303)
evil = "<script>alert(1)</script>"
e, r = login("ed", sid="e1", tamper={"name": evil}); check("invited person gets in", inside(e))
check("names are escaped", evil not in a.get(APP + "/admin/people").text and "&lt;script&gt;" in a.get(APP + "/admin/people").text)
check("editor can't open admin pages", e.get(APP + "/admin/people").status_code == 403)
check("editor can't post admin forms", post(e, "/admin/people", csrf=token(e, "/"), do="add", email="y@example.com", role="admin").status_code == 403)
te = token(e, "/"); nav = e.get(APP + "/").text
check("editors see only their pages", all("/admin/" + p in nav for p in ["trackers", "trash", "layout", "logos", "webhooks", "keys"]) and "/requests" in nav and not any("/admin/" + p in nav for p in ["people", "settings", "branding", "activity"]))
for p in ["people", "settings", "activity", "titles"]: check("editor can't open " + p, e.get(APP + "/admin/" + p).status_code == 403)
for p, d in [("keys", {"do": "add", "name": "x", "days": "30", "access": "full"}), ("settings", {"do": "tmdb_key", "value": "x"})]: check("editor can't change " + p, post(e, "/admin/" + p, csrf=te, **d).status_code == 403)
check("editor can open trackers, logos and webhooks", all(e.get(APP + "/admin/" + p).status_code == 200 for p in ["trackers", "logos", "webhooks"]))
made = post(e, "/admin/webhooks", csrf=te, do="add", name="Editor's", may="requests").text; eid = re.search(r'name="id" value="(\w+)"', made).group(1)
check("editor can make, pause, resume and remove a webhook", 'id="fresh"' in made and all(post(e, "/admin/webhooks", csrf=te, do=d, id=eid).status_code == 303 for d in ["pause", "resume", "remove"]) and eid not in e.get(APP + "/admin/webhooks").text)
check("editor can change trackers", post(e, "/admin/trackers", csrf=te, do="remove", id="none").status_code == 303)
check("removing a title needs a token", post(e, "/title/" + "a" * 32, v="x").status_code == 403 and post(e, "/title/" + "a" * 32, csrf="wrong").status_code == 403)
check("only Notion IDs reach Notion", all(e.get(APP + "/title/" + p).status_code == 404 for p in ["x", "..%2Fusers", "a" * 31 + "%3F"]) and post(e, "/title/..%2Fusers", csrf=te).status_code == 404)
check("browsing works without a tracker", e.get(APP + "/tracker").status_code == 200)
check("editing needs a token", post(e, "/title/" + "a" * 32 + "/edit", part="art").status_code == 403)
role = lambda r: subprocess.run([*SQL, f"UPDATE users SET role = '{r}' WHERE email = 'ed@example.com'"], check=True, capture_output=True)
# Every account is an editor or an administrator. Should the database ever hold any other role, it must not be able to change anything.
role("unknown")
check("an unknown role can only look", inside(e) and e.get(APP + "/tracker").status_code == 200)
check("an unknown role can't change anything", all(post(e, p, csrf=te, part="art", do="remove", id="x").status_code == 403 for p in ["/title/" + "a" * 32, "/title/" + "a" * 32 + "/edit", "/save", "/undo", "/updates", "/requests", "/admin/webhooks", "/title/" + "a" * 32 + "/refresh", "/admin/layout", "/admin/layout/page", "/admin/layout/fields", "/admin/trash", "/admin/titles", "/admin/trackers", "/admin/logos/fetch", "/admin/people"]))
check("an unknown role can't open editors' pages", all(e.get(APP + p).status_code == 403 for p in ["/add", "/updates", "/requests", "/admin/webhooks", "/admin/layout", "/admin/trash", "/admin/trackers"]))
check("an unknown role can't have keys", e.get(APP + "/admin/keys").status_code == 403 and post(e, "/admin/keys", csrf=te, do="add", name="x", days="30").status_code == 403)
check("an unknown role can't upload logos", e.post(APP + "/admin/logos", data={"csrf": te, "platform": "Hulu", "reset": "yes"}, files={"file": ("", b"")}, allow_redirects=False).status_code == 403)
role("editor")
check("tracker changes need a token", post(e, "/admin/trackers", do="remove", id="none").status_code == 403)
check("trackers and logos are closed to strangers", all(requests.get(APP + p, allow_redirects=False).status_code == 303 for p in ["/admin/trackers", "/admin/logos", "/admin/trackers/new/2030"]) and requests.post(APP + "/admin/logos/fetch", allow_redirects=False).status_code == 303)
check("editor can upload a logo", e.post(APP + "/admin/logos", data={"csrf": te, "platform": "Hulu", "reset": "yes"}, files={"file": ("", b"")}, allow_redirects=False).status_code == 303)
check("another person's token refused", post(a, "/admin/people", csrf=token(e, "/"), do="add", email="y@example.com").status_code == 403)
check("SQL text is only text", post(a, "/admin/people", csrf=t, do="remove", id="' OR '1'='1").status_code == 400 and inside(e))

# API keys
html = post(a, "/admin/keys", csrf=t, do="add", name="test", days="30", access="full").text
key = re.search(r"lhst_[\w-]+", html).group(0); H = {"Authorization": "Bearer " + key}
check("key works", requests.get(APP + "/api/v1/me", headers=H).json()["admin"] is True)
check("key is shown once", key not in a.get(APP + "/admin/keys").text)
check("key can't open pages", requests.get(APP + "/admin/people", headers=H, allow_redirects=False).status_code == 303)
check("cookie can't use the API", a.get(APP + "/api/v1/me").status_code == 401)
html = post(e, "/admin/keys", csrf=te, do="add", name="helper", days="30").text
E = {"Authorization": "Bearer " + re.search(r"lhst_[\w-]+", html).group(0)}
check("an editor's key works as them, without full access", requests.get(APP + "/api/v1/me", headers=E).json()["admin"] is False and requests.get(APP + "/api/v1/logos", headers=E).status_code == 200)
check("an editor's key can't reach administration", all(requests.get(APP + "/api/v1/" + p, headers=E).status_code == 403 for p in ["people", "keys", "settings", "activity"]))
mine, all_keys = e.get(APP + "/admin/keys").text, a.get(APP + "/admin/keys").text
check("editors see only their own keys", "helper" in mine and "<strong>test<" not in mine and "helper" in all_keys and "<strong>test<" in all_keys)
other = re.search(r'<strong>test<.*?name="id" value="(\w+)"', all_keys, re.S).group(1); own = re.search(r'<strong>helper<.*?name="id" value="(\w+)"', mine, re.S).group(1)
post(e, "/admin/keys", csrf=te, do="revoke", id=other); check("editors can't revoke other people's keys", requests.get(APP + "/api/v1/me", headers=H).status_code == 200)
post(e, "/admin/keys", csrf=te, do="revoke", id=own); check("editors can revoke their own", requests.get(APP + "/api/v1/me", headers=E).status_code == 401)
check("wrong key refused", requests.get(APP + "/api/v1/me", headers={"Authorization": "Bearer lhst_x"}).status_code == 401)

# The API does what the pages do
def api(m, path, h=H, **k): return requests.request(m, APP + "/api/v1/" + path, headers=h, **k)
check("a short key name is required", api("POST", "keys", json={"name": " ", "days": 30}).status_code == 400 and api("POST", "keys", json={"name": "x", "days": 9999}).status_code == 400)
L = {"Authorization": "Bearer " + api("POST", "keys", json={"name": "everyday", "days": 30}).json()["key"]}
check("keys are standard unless asked", api("GET", "me", L).json()["admin"] is False and [k["full_access"] for k in api("GET", "keys").json() if k["name"] == "everyday"] == [False])
check("listing never shows keys", "lhst_" not in api("GET", "keys").text)
png = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==")
guarded = [("GET", "people", None), ("POST", "people", {"email": "z@example.com", "admin": True}), ("PATCH", "people/x", {"admin": True}), ("DELETE", "people/x", None), ("POST", "people/x/invitation", {"email": False}),
           ("DELETE", "people/x/invitation", None), ("GET", "keys", None), ("POST", "keys", {"name": "x", "days": 30, "full_access": True}), ("DELETE", "keys/x", None), ("GET", "settings", None), ("PUT", "branding", {"name": "x", "background": "#000000", "accent": "#ffffff", "highlight": "#ffffff"}), ("PUT", "branding/logo", None), ("DELETE", "branding/icon", None),
           ("PUT", "settings/tmdb_key", {"value": "x"}), ("POST", "storage", {"url": "postgres://x"}), ("GET", "activity", None), ("GET", "import", None), ("POST", "import", None), ("PUT", "titles-in", {"in_app": False}), ("GET", "notion", None), ("POST", "notion", None), ("DELETE", "notion", None),
           ("GET", "pictures/storage", None), ("PUT", "pictures/storage", {"endpoint": "http://x", "bucket": "x", "region": "x", "key": "x", "secret": "x"}), ("POST", "pictures/move", {"to_s3": True}), ("DELETE", "trash", None), ("DELETE", "trash/x", None)]
for m, p, b in guarded: check(f"standard key refused: {m} {p}", api(m, p, L, json=b).status_code == 403)
hk = api("POST", "webhooks", L, json={"name": "Everyday", "may": ["requests"]}).json()
check("a standard key can manage webhooks", hk["id"] in [h["id"] for h in api("GET", "webhooks", L).json()] and api("PATCH", "webhooks/" + hk["id"], L, json={"paused": True}).status_code == 204 and api("DELETE", "webhooks/" + hk["id"], L).status_code == 204 and api("GET", "webhooks", L).json() == [])
spec = requests.get(APP + "/api/openapi.json").json()["paths"]
check("the address other apps post to is described, and needs no key", spec["/hooks/{secret}"]["post"]["security"] in ([], [{}]))
for path, methods in spec.items():
    if path.startswith("/hooks/"): continue
    for m in methods: check(f"closed without a key: {m} {path}", requests.request(m, APP + re.sub(r"\{\w+\}", "1", path)).status_code == 401)
before = a.get(APP + "/logo/Hulu").content
r = api("PUT", "logos/Hulu", L, data=png); check("a standard key can replace a logo", r.status_code == 204 and a.get(APP + "/logo/Hulu").content != before and api("GET", "logos/Hulu", L).content == a.get(APP + "/logo/Hulu").content)
check("uploads are checked", api("PUT", "logos/Hulu", L, data=b"<svg onload=alert(1)>").status_code == 400 and api("PUT", "logos/Hulu", L, data=b"").status_code == 400 and api("PUT", "logos/Hulu", L, data=b"x" * (4 << 20)).status_code == 413)
check("the API can remove a logo", api("DELETE", "logos/Hulu", L).status_code == 204 and a.get(APP + "/logo/Hulu").content == before)
# Titles kept in the app
years = api("POST", "years/2026", L, json={}).json(); y26 = years[0]["id"]
check("a year can be added once", len(years) == 1 and years[0]["main"] and api("POST", "years/2026", L, json={}).status_code == 400)
row1 = {"kind": "tv", "tmdb_id": 1, "season": 1, "cover": None, "values": {"Title": "Test " + evil, "Category": "Television", "Season": "S01", "Air Dates": {"start": "2026-01-08", "end": "2026-03-05"}, "Quarter": "Q1", "Year": "2026", "Logline": evil}}
r = api("POST", "entries", L, json=row1); pid = r.json().get("page_id", "x"); check(f"a title can be added {r.text if r.status_code != 200 else str()}", r.status_code == 200)
check("only once", api("POST", "entries", L, json=row1).status_code == 409)
# An address with punctuation in its host would start a rule of its own in the page's security policy
for bad in ["https://a;sandbox/x.jpg", "https://a,b/x.jpg", "https://a;script-src-elem/x.jpg"]: check("artwork address refused: " + bad, api("PATCH", "entries/" + pid, L, json={"cover": bad}).status_code == 400)
def together(jobs):
    out = [None] * len(jobs); ts = [threading.Thread(target=lambda i=i, j=j: out.__setitem__(i, j())) for i, j in enumerate(jobs)]
    [x.start() for x in ts]; [x.join() for x in ts]; return out
news = {"Coverage": "Full", "Production Notes": "p", "Story Synopsis": "s", "Total Episodes": "8eps", "Podcast": ["Lorehounds"], "Genre": ["New one"]}
out = together([lambda k=k, v=v: api("PATCH", "entries/" + pid, L, json={"values": {k: v}, "new_options": [k]}).status_code for k, v in news.items()])
kept = json.dumps(api("GET", "entries/" + pid, L).json()["entry"]["cells"]); check(f"changes made at the same moment all stay {out}", set(out) == {204} and all(f'"{k}"' in kept for k in news))
out = together([lambda n=n: api("PATCH", "entries/" + pid, L, json={"values": {"Coverage": f"Choice {n}"}, "new_options": ["Coverage"]}).status_code for n in range(6)])
have = [o["name"] for c in api("GET", "fields", L).json() if c["name"] == "Coverage" for o in c["options"]]; check("choices added at the same moment all stay", all(f"Choice {n}" in have for n in range(6)))
# Anyone can ask for these, as many as they like at once
big = "b" * 40; subprocess.run([*SQL, f"INSERT INTO pictures (id, mime, place, data, size, created) VALUES ('{big}', 'image/png', 'database', REPEAT('A', 8000000), 6000000, 9999999999)"], check=True, capture_output=True)
out = together([lambda: (lambda r: (r.status_code, len(r.content)))(requests.get(APP + "/picture/" + big, timeout=60)) for _ in range(30)])
check(f"many large pictures at once don't bring the app down {set(out)}", (200, 6000000) in out and all(o == (200, 6000000) or o[0] == 429 for o in out))
subprocess.run([*SQL, f"DELETE FROM pictures WHERE id = '{big}'"], check=True, capture_output=True)
check("a sign-out notice can only be small", requests.post(APP + "/auth/backchannel-logout", data={"logout_token": "a" * 100000}).status_code == 413)
# A show that runs into the next year
both = {**row1, "tmdb_id": 2, "values": {**row1["values"], "Title": "Crossing", "Air Dates": {"start": "2026-12-08", "end": "2027-02-09"}, "Quarter": "Q4"}}
r = api("POST", "entries", L, json=both).json(); other = (r.get("also") or [{}])[0]; one = lambda p: api("GET", "entries/" + p, L); there = json.dumps(one(other.get("page_id", "x")).json())
years = {y["year"]: y["id"] for y in api("GET", "trackers", L).json()}; y27 = years.get(2027, "x")
check("a missing year is added when a title needs it", set(years) == {2026, 2027})
check("a show that runs on goes in both years", other.get("year") == 2027 and "2026-2027" in there and '"Q1"' in there and "2026-2027" not in json.dumps(one(r["page_id"]).json()))
check("and only once in each", api("POST", "entries", L, json=both).status_code == 409 and sum(x["title"] == "Crossing" for x in api("GET", "entries?tracker=" + y27, L).json()) == 1)
field = lambda p, n: json.dumps(dict(one(p).json()["entry"]["cells"]).get(n))
check("the two know of each other", [x["page_id"] for x in one(r["page_id"]).json()["also"]] == [other["page_id"]] and [x["year"] for x in one(other["page_id"]).json()["also"]] == [2026])
api("PATCH", "entries/" + other["page_id"], L, json={"values": {"Logline": "Changed once"}, "cover": "https://image.tmdb.org/t/p/original/x.jpg"})
check("a change in one year shows in the other", "Changed once" in field(r["page_id"], "Logline") and one(r["page_id"]).json()["entry"]["cover"].endswith("/x.jpg"))
api("PATCH", "entries/" + r["page_id"], L, json={"values": {"Quarter": "TBD"}})
check("but not how it is filed", "TBD" in field(r["page_id"], "Quarter") and "Q1" in field(other["page_id"], "Quarter"))
check("the page says so to editors only", "Also in" in e.get(APP + "/title/" + r["page_id"]).text and "Also in" not in requests.get(APP + "/title/" + r["page_id"]).text)
check("removing takes both, listed once", api("DELETE", "entries/" + other["page_id"], L).status_code == 204 and one(r["page_id"]).status_code == 404 and [x["years"] for x in api("GET", "trash", L).json() if x["title"] == "Crossing"] == [[2026, 2027]])
check("restoring brings both back", api("POST", "trash/" + r["page_id"], L).status_code == 204 and one(r["page_id"]).status_code == 200 == one(other["page_id"]).status_code)
api("PATCH", "entries/" + r["page_id"], L, json={"values": {"Air Dates": {"start": "2027-01-06", "end": "2027-03-01"}}})
moved = requests.get(APP + "/title/" + r["page_id"], allow_redirects=False)
check("new dates take it off a year it no longer airs in", one(r["page_id"]).status_code == 404 and '"2027"' in field(other["page_id"], "Year") and moved.status_code == 303 and other["page_id"] in moved.headers["location"])
api("PATCH", "entries/" + other["page_id"], L, json={"values": {"Air Dates": {"start": "2026-12-08", "end": "2027-02-09"}}})
check("and put it back when it does again", "2026-12-08" in field(r["page_id"], "Air Dates") and "2026-2027" in field(other["page_id"], "Year"))
check("deleting for good takes both", api("DELETE", "entries/" + r["page_id"], L).status_code == 204 and api("DELETE", "trash/" + other["page_id"]).status_code == 204 and not any(x["title"] == "Crossing" for x in api("GET", "trash", L).json()))
r = api("POST", "entries", L, json=both).json(); other = (r.get("also") or [{}])[0]
hand = api("POST", "entries", L, json={**both, "tmdb_id": 9, "tracker": y27, "values": {**both["values"], "Title": "By hand", "Air Dates": {"start": "2027-02-01", "end": "2027-03-01"}, "Year": "2027", "Quarter": "Q1"}}).json()
api("PATCH", "entries/" + hand["page_id"], L, json={"values": {"Air Dates": {"start": "2026-12-20", "end": "2027-03-01"}}})
check("dates moved back over New Year add the year before", [x["year"] for x in one(hand["page_id"]).json()["also"]] == [2026] and api("DELETE", "entries/" + hand["page_id"], L).status_code == 204)
# Which years a title is listed in
def listings():
    yr = {t["year"]: t["id"] for t in api("GET", "trackers", L).json()}; y1, y2 = sorted(yr)[:2]
    def put_in(y, title, cat="Television", dates=None, **k): return api("POST", "entries", L, json={"kind": "tv" if cat == "Television" else "movie", "tracker": yr[y], "values": {"Title": title, "Category": cat, **({"Season": "S01"} if cat == "Television" else {}), **({"Air Dates": dict(zip(["start", "end"], dates))} if dates else {})}, **k}).json()["page_id"]
    def years_of(title): return [y for y in sorted(yr) for x in api("GET", "entries?tracker=" + yr[y], L).json() if x["title"] == title]
    def list_in(id, *y): return api("PUT", f"entries/{id}/years", L, json={"years": list(y)})
    early, late = (f"{y1}-03-24", f"{y1}-05-05"), (f"{y2}-03-24", f"{y2}-05-05")
    u1 = put_in(y2, "Undated one"); r = list_in(u1, y1); check("an undated title can be moved to another year", r.json() == {"page_id": u1} and years_of("Undated one") == [y1] and f'"{y1}"' in field(u1, "Year"))
    check("it can be in both, or go back to one", list_in(u1, y1, y2).status_code == 200 and years_of("Undated one") == [y1, y2] and list_in(u1, y1).json() == {"page_id": u1} and years_of("Undated one") == [y1])
    check("but not in none, or one without a tracker", [list_in(u1, *y).status_code for y in [[], [1999]]] == [400, 400] and years_of("Undated one") == [y1])
    d1, d2 = put_in(y1, "Devil", dates=early), put_in(y2, "Devil", dates=early, allow_duplicate=True); check("a second entry in the wrong year can be taken off it", list_in(d2, y1).json() == {"page_id": d1} and years_of("Devil") == [y1] and f"/title/{d1}" in e.get(APP + "/title/" + d2, allow_redirects=False).headers["Location"])
    w1, w2 = put_in(y1, "Twins"), put_in(y2, "Twins", dates=late, allow_duplicate=True); api("PATCH", "entries/" + w2, L, json={"values": {"Air Dates": dict(zip(["start", "end"], early)), "Logline": "The newer"}}); check("new dates join an entry that is there already", years_of("Twins") == [y1] and "The newer" in api("GET", "entries/" + w1, L).text)
    f1 = put_in(y2, "Film", "Movie", late); api("PATCH", "entries/" + f1, L, json={"values": {"Air Dates": dict(zip(["start", "end"], early))}}); check("a movie follows its date to the year before", years_of("Film") == [y1])
    x = e.get(APP + f"/title/{u1}?v=&edit=fields").text; was = unescape(re.search(r'name="was" value="([^"]*)"', x).group(1)); form = [("csrf", te), ("part", "fields"), ("v", ""), ("was", was), ("f:Title", "Undated one"), ("f:Category", "Television"), ("f:Season", "S01"), ("f:Year", str(y1)), ("was_listed", str(y1))]
    r = e.post(APP + f"/title/{u1}/edit", data=form + [("listed", str(y1)), ("listed", str(y2))], allow_redirects=False); check("the years can be ticked on the page", 'name="was_listed" value="%s"' % y1 in x and r.status_code == 303 and years_of("Undated one") == [y1, y2])
    x = e.post(APP + f"/title/{u1}/edit", data=form[:-1] + [("was_listed", f"{y1},{y2}")]); check("leaving all of them out is refused", "at least one year" in x.text and years_of("Undated one") == [y1, y2])
    e.post(APP + "/title/" + u1, data={"csrf": te, "only": str(y1)}); left = years_of("Undated one"); check("a title can be removed from one year only", left == [y2])
    for id in [u1, d1, d2, w1, w2, f1]: api("DELETE", "entries/" + id, L)
    for n in ["Undated one", "Devil", "Twins", "Film"]:
        for y in yr:
            for x in api("GET", "entries?tracker=" + yr[y], L).json(): x["title"] == n and api("DELETE", "entries/" + x["page_id"], L)
    for x in api("GET", "trash", L).json(): x["title"] in ["Undated one", "Devil", "Twins", "Film"] and api("DELETE", "trash/" + x["page_id"])
listings()
lone = {"kind": "tv", "season": 3, "values": {"Title": "Nowhere", "Category": "Television", "Season": "S03", "Air Dates": {"start": "2026-12-20", "end": "2027-01-20"}}}
made = api("POST", "entries", L, json=lone).json(); pid2 = made.get("page_id", "x"); second = (made.get("also") or [{}])[0].get("page_id", "x")
check("a title can be added without TMDB, and its filing worked out", all(w in field(pid2, n) for n, w in [("Quarter", "Q4"), ("Year", '"2026"'), ("Week Day", "Sun")]) and "2026-2027" in field(second, "Year"))
check("also only once", api("POST", "entries", L, json=lone).status_code == 409)
other_one = api("POST", "entries", L, json={**lone, "values": {**lone["values"], "Title": "Elsewhere"}}); check("two of them don't get in each other's way", other_one.status_code == 200)
x = e.get(APP + "/add/by-hand?kind=tv&title=%3Cb%3EName&season=12").text; check("the form for it opens", 'value="&lt;b&gt;Name"' in x and 'value="+S12"' in x and 'name="id"' not in x)
check("the API drafts one", api("GET", "draft?kind=tv&title=Name&season=2", L).json()["values"]["Season"] == "S02" and api("GET", "draft?kind=tv", L).status_code == 400)
check("undoing takes back both years of it", post(a, "/undo", csrf=token(a, "/"), page_id=pid2).status_code == 303 and one(second).status_code == 404 and api("DELETE", "entries/" + other_one.json()["page_id"], L).status_code == 204)
far = {**row1, "tmdb_id": 5, "values": {**row1["values"], "Title": "Far", "Air Dates": {"start": "2035-01-08", "end": "2035-03-05"}}}
check("a year far away is not made by itself", api("POST", "entries", L, json=far).status_code == 400 and len(api("GET", "trackers", L).json()) == 2)
film = api("POST", "entries", L, json={**both, "kind": "movie", "season": None, "tmdb_id": 3, "values": {**both["values"], "Title": "Film", "Category": "Movie", "Season": ""}}).json()
check("a movie stays in its own year", film.get("also") == [])
check("undoing takes both back", post(a, "/undo", csrf=token(a, "/"), page_id=r["page_id"]).status_code == 303 and all(api("GET", "entries/" + p, L).status_code == 404 for p in [r["page_id"], other["page_id"]]))
check("cleared up", api("DELETE", "entries/" + film["page_id"], L).status_code == 204 and api("DELETE", "trash").status_code < 300 and api("DELETE", "trackers/" + y27, L).status_code == 204)
pub = requests.get(APP + "/").text; page = requests.get(APP + "/title/" + pid).text
check("visitors see it, escaped", "&lt;script&gt;" in pub and evil not in pub and "&lt;script&gt;" in page and evil not in page and "/edit" not in page and "csrf" not in page)
check("editors can change it", "?edit=" in e.get(APP + "/title/" + pid).text or "edit=" in e.get(APP + "/title/" + pid).text)
check("times are checked", api("PATCH", "entries/" + pid, L, json={"values": {"Air Time": "9pm"}}).status_code == 400 and api("PATCH", "entries/" + pid, L, json={"values": {"Air Time": "21:00"}}).status_code == 204)
check("times carry their offset", 'datetime="2026-01-08T21:00:00-05:00"' in requests.get(APP + "/title/" + pid).text)
check("links must be web addresses", api("PATCH", "entries/" + pid, L, json={"values": {"IMDb": "javascript:alert(1)"}}).status_code == 400 and api("PATCH", "entries/" + pid, L, json={"cover": "javascript:alert(1)"}).status_code == 400)
cells = lambda: dict(api("GET", "entries/" + pid, L).json()["entry"]["cells"])
fields = api("GET", "fields", L).json(); cov = next(f for f in fields if f["name"] == "Coverage"); cov["public"] = False; cov["options"] = [{"name": "Full secret", "color": "red"}]
check("fields can be changed", api("PUT", "fields", L, json={"fields": fields + [{"name": "Rating", "label": "Rating", "type": "number"}]}).status_code == 200)
api("PATCH", "entries/" + pid, L, json={"values": {"Coverage": "Full secret", "Rating": "9"}})
api("PUT", "page", L, json=[{"what": w} for w in ["@title", "Coverage", "Rating", "Logline"]])
words = lambda who: " ".join(re.findall(r'data-words="([^"]*)"', who.get(APP + "/").text))
check("everyone can filter Browse, but not by hidden fields", words(requests) and "Full secret" not in words(requests) and "Full secret" in words(e))
check("hidden fields stay out of the details too", "Full secret" not in requests.get(APP + "/title/" + pid + "/details").text and requests.get(APP + "/title/" + pid + "/details").status_code == 200)
check("hidden fields stay hidden from visitors", "Full secret" not in requests.get(APP + "/title/" + pid).text and "Full secret" in e.get(APP + "/title/" + pid).text and "Rating" in requests.get(APP + "/title/" + pid).text)
v = api("POST", "views", L, json={"name": evil, "type": "table", "fields": [{"name": "Coverage"}, {"name": "Rating"}], "group_by": "Coverage"}).json()
x = requests.get(APP + "/?v=" + v["id"]).text; check("nor in views, or by grouping on them", "Full secret" not in x and "<th>Coverage" not in x and evil not in x and "Rating" in x and "Full secret" in e.get(APP + "/?v=" + v["id"]).text)
cov["options"][0]["name"] = "Some"; api("PUT", "fields", L, json={"fields": api("GET", "fields", L).json()[:0] + [cov if f["name"] == "Coverage" else f for f in api("GET", "fields", L).json()], "renamed": {"Coverage": {"Full secret": "Some"}}})
check("renamed options are followed", cells()["Coverage"]["tags"][0]["name"] == "Some")
check("built-in fields can't go", api("PUT", "fields", L, json={"fields": fields[1:]}).status_code == 400)
check("views can be deleted", api("DELETE", "views/" + v["id"], L).status_code == 204 and api("DELETE", "views/" + v["id"], L).status_code == 404)
lt = token(e, "/admin/layout"); vid = api("GET", "views", L).json()[0]["id"]
f = [("csrf", lt), ("name", "Mine"), ("kind", "gallery"), ("cover", "yes"), ("field", "Title"), ("field", "Logline")]
send = lambda path, data, s=e: s.post(APP + path, data=data, allow_redirects=False)
check("previews change nothing", "Mine" not in e.get(APP + "/admin/layout").text and send(f"/admin/layout/view/{vid}/preview", f).status_code == 200 and "Mine" not in e.get(APP + "/admin/layout").text)
check("the view editor saves", send("/admin/layout/view/" + vid, f + [("do", "save")]).status_code == 303 and [x["name"] for x in api("GET", "views", L).json()[0]["fields"]] == ["Title", "Logline"])
check("layout changes need a token", send("/admin/layout/view/" + vid, f[1:]).status_code == 403 and send("/admin/layout/page", [("piece", "@title")]).status_code == 403)
check("the page editor saves", send("/admin/layout/page", [("csrf", lt), ("piece", "@title"), ("piece", "Logline"), ("look", "section"), ("do", "save")]).status_code == 303 and len(api("GET", "page", L).json()) == 2)
check("editors' layout pages open", all(e.get(APP + p).status_code == 200 for p in ["/admin/layout", "/admin/layout/page", "/admin/layout/fields", "/admin/layout/view/" + vid, "/updates", "/add", "/admin/trash"]))
check("a year with titles stays", api("DELETE", "trackers/" + y26, L).status_code == 400)
check("removed titles can come back", api("DELETE", "entries/" + pid, L).status_code == 204 and requests.get(APP + "/title/" + pid).status_code == 404 and api("GET", "trash", L).json()[0]["page_id"] == pid and api("POST", "trash/" + pid, L).status_code == 204 and requests.get(APP + "/title/" + pid).status_code == 200)
api("DELETE", "entries/" + pid, L)
offers = lambda: [x["what"] for x in api("GET", "activity").json() if x["restores"] == pid]
mark = 'name="id" value="' + pid
check("Activity offers it at the latest removal only", len(offers()) == 1 and offers()[0].startswith("Removed") and a.get(APP + "/admin/activity").text.count(mark) == 1)
check("and restores it", post(a, "/admin/trash", csrf=token(a), do="restore", id=pid).status_code in (200, 303) and one(pid).status_code == 200 and offers() == [] and mark not in a.get(APP + "/admin/activity").text)
check("editors can't delete for good", post(e, "/admin/trash", csrf=te, do="empty").status_code == 403 and post(e, "/admin/trash", csrf=te, do="delete", id=pid).status_code == 403)
check("Browse can be closed", api("PUT", "settings/browse_public", json={"value": "no"}).status_code == 204 and all(requests.get(APP + p, allow_redirects=False).status_code == 303 for p in ["/", "/title/" + pid, "/title/" + pid + "/details", "/logo/Hulu"]) and inside(e) and api("PUT", "settings/browse_public", json={"value": "yes"}).status_code == 204)
check("storage is tried before it's saved", api("PUT", "pictures/storage", json={"endpoint": "http://127.0.0.1:1", "bucket": "x", "region": "x", "key": "x", "secret": "x"}).status_code == 500 and api("GET", "pictures/storage").json()["bucket"] is None)

# Webhooks, and the titles other apps ask for through them
made = post(a, "/admin/webhooks", csrf=t, do="add", name="Home " + evil, may="requests").text; hook = re.search(r'id="fresh">([^<]+)<', made).group(1)
check("a webhook's address is long and shown once", hook.startswith(APP + "/hooks/") and len(hook.split("/")[-1]) >= 43 and hook not in a.get(APP + "/admin/webhooks").text and evil not in made)
kept = subprocess.run([*SQL, "SELECT * FROM webhooks"], check=True, capture_output=True).stdout.decode(); check("only its hash is kept", "Home" in kept and hook.split("/")[-1] not in kept)
check("making one needs a token, a name and a choice", [post(a, "/admin/webhooks", **d).status_code for d in [{"do": "add", "name": "x", "may": "requests"}, {"csrf": t, "do": "add", "name": " ", "may": "requests"}, {"csrf": t, "do": "add", "name": "x"}]] == [403, 400, 400])
def tell(b=None, to=None, ip="198.51.100.7", **k): return requests.post(to or hook, headers={"X-Forwarded-For": ip}, json=b, **k)
def said(b, **k): r = tell(b, **k); return r.json().get("result") if r.status_code == 200 else r.status_code
queue = lambda more="": api("GET", "requests" + more, L).json()
full = {"event": "watching", "text": "x", "content": "x", "person": "Josh", "title": "Silo", "year": 2023, "type": "show", "season": 2, "episodes": 10, "starts": "2024-11-15", "network": "Apple TV+", "genres": "drama", "overview": "o", "poster": "https://wsrv.nl/?url=x", "link": "https://calendar.example.com/title/1",
        "tmdb_id": 125988, "tvdb_id": 403245, "imdb_id": "tt14688458", "trakt_id": 180770, "simkl_id": None, "at": 1735689600, "allowed_mentions": {"parse": []}, "nobody_knows_this": [1]}
check("a test queues nothing", said({"event": "test", "title": None, "type": None}) == "ignored" and queue() == [])
check("someone who stopped watching isn't a request", said({**full, "event": "unwatched"}) == "ignored" and queue() == [])
rows_before = api("GET", "entries", L).text
check("a title is queued", said(full) == "queued" and [(x["title"], x["season"], x["people"], x["through"], x["tmdb_id"], x["poster"]) for x in queue()] == [("Silo", 2, ["Josh"], ["Home " + evil], 125988, None)])
check("a request leads to TMDB", 'href="https://www.themoviedb.org/tv/125988"' in e.get(APP + "/requests").text)
check("the same delivery twice is one request", said(full) == "already_waiting" and len(queue()) == 1 and queue()[0]["people"] == ["Josh"])
check("a second person joins the line", said({**full, "person": "Anna"}) == "already_waiting" and [x["people"] for x in queue()] == [["Josh", "Anna"]])
check("another season has a line of its own", said({**full, "season": 3, "tmdb_id": "125988"}) == "queued" and len(queue()) == 2)
check("without a number the name counts", said({"title": "silo", "type": "tv", "season": 2}) == "already_waiting" and said({"title": "Unlisted", "type": "series", "season": 1}) == "queued")
check("films have no season", said({"title": "Heat", "type": "film", "year": 1995, "season": 4}) == "queued" and next(x for x in queue() if x["title"] == "Heat")["season"] is None)
check("at the same moment it's still one", sorted(together([lambda: said({"title": "Twice", "type": "tv", "season": 1})] * 6)) == ["already_waiting"] * 5 + ["queued"])
check("nothing on the tracker changes", api("GET", "entries", L).text == rows_before)
check("a title on the tracker isn't queued", said({"title": "x", "type": "tv", "tmdb_id": 1, "season": 1}) == "already_on_tracker" and said({"title": "TEST " + evil, "type": "tv", "season": 1}) == "already_on_tracker")
check("text from strangers is only text", said({"title": "Bad " + evil, "type": "movie", "person": evil, "link": "javascript:alert(1)", "network": evil}) == "queued" and next(x for x in queue() if x["title"].startswith("Bad"))["link"] is None)
x = e.get(APP + "/requests"); check("the page shows it safely", x.status_code == 200 and evil not in x.text and "Bad &lt;script&gt;" in x.text and "javascript:" not in x.text and "wsrv" not in x.text and "https://calendar.example.com/title/1" in x.text and "Josh, Anna" in x.text and f'/add/tv/125988/2?request={next(i["id"] for i in queue() if i["season"] == 2)}' in x.text)
check("it is counted in the menu", re.search(r'Requests <span class="count">%d<' % len(queue()), x.text) is not None)
check("what can't be understood is refused for good", [tell(b).status_code for b in [[], "x", {"title": "x"}, {"type": "show"}, {"title": "x", "type": "song"}]] == [400] * 5 and requests.post(hook, data=b"{", headers={"X-Forwarded-For": "198.51.100.7"}).status_code == 400 and tell({**full, "overview": "x" * 70000}).status_code == 400)
qid = lambda name: next((x["id"] for x in queue() if x["title"] == name), "x")
gone = qid("Twice")
check("dismissing needs a token", post(e, "/requests", do="dismiss", id=gone).status_code == 403 and qid("Twice") == gone)
check("a dismissed title doesn't come back", post(e, "/requests", csrf=te, do="dismiss", id=gone).status_code == 303 and said({"title": "Twice", "type": "tv", "season": 1}) == "ignored" and qid("Twice") == "x" and [x["id"] for x in queue("?dismissed=true")] == [gone])
check("unless someone puts it back", api("POST", "requests/" + gone, L).status_code == 204 and qid("Twice") == gone and api("POST", "requests/" + gone, L).status_code == 404)
check("the API dismisses too", api("DELETE", "requests/" + gone, L).status_code == 204 and api("DELETE", "requests/" + gone, L).status_code == 404 and qid("Twice") == "x")
hand = lambda title, **k: api("POST", "entries", L, json={"kind": "tv", "values": {"Title": title, "Category": "Television", "Season": "S01", "Air Dates": {"start": "2026-03-01", "end": "2026-04-01"}}, **k})
extra = [hand("Unlisted").json()["page_id"]]; check("added another way, its request goes too", qid("Unlisted") == "x")
said({"title": "Nameless", "type": "tv"}); rid = qid("Nameless")
x = e.get(APP + "/add/by-hand?kind=tv&title=Known+as+this&season=1&request=" + rid).text; check("opening the form changes nothing", f'name="request" value="{rid}"' in x and qid("Nameless") == rid)
check("the form shows what a title without artwork looks like", 'class="cover stand"' in x)
f = [("csrf", te), ("kind", "tv"), ("season", "1"), ("request", rid), ("f:Title", "Known as this"), ("f:Category", "Television"), ("f:Season", "S01"), ("s:Air Dates", "2026-03-01"), ("e:Air Dates", "2026-04-01")]
x = e.post(APP + "/preview", data=f).text; check("nor does the preview, which takes it along", f'name="request" value="{rid}"' in x and qid("Nameless") == rid)
check("and so does the preview", 'class="cover stand"' in x and "No artwork" not in x)
r = e.post(APP + "/save", data=f, allow_redirects=False); extra.append(re.search(r"added=(\w+)", r.headers.get("Location", "added=x")).group(1)); check("saving takes it off the queue, whatever its name", r.status_code == 303 and qid("Nameless") == "x")
log = [x["what"] for x in api("GET", "activity").json()]; check("adding, dismissing and webhooks are in the activity list", all(any(w.startswith(s) for w in log) for s in ["Answered the request for “Nameless”", "Dismissed the request for “Twice”", "Created the webhook “Home"]))
unknown = tell(full, to=APP + "/hooks/" + "a" * 43); hid = api("GET", "webhooks").json()[0]
check("webhooks are listed without their address", hid["last_used"] and hid["may"] == ["requests"] and hid["made_by"] and "address" not in hid and "hash" not in hid)
waiting = len(queue()); same = lambda r: (r.status_code, r.content) == (404, unknown.content)
check("a paused address looks unknown, at once", post(a, "/admin/webhooks", csrf=t, do="pause", id=hid["id"]).status_code == 303 and same(tell(full)) and same(tell({"event": "test"})) and same(requests.post(hook, data=b"{", headers={"X-Forwarded-For": "198.51.100.7"})) and same(requests.post(APP + "/hooks/%FF", headers={"X-Forwarded-For": "198.51.100.7"})))
check("and works again after", api("PATCH", "webhooks/" + hid["id"], json={"paused": False}).status_code == 204 and said({"event": "test"}) == "ignored")
check("the address opens nothing else", requests.get(hook).status_code == 405 and requests.get(APP + "/api/v1/requests", headers={"Authorization": "Bearer " + hook.split("/")[-1]}).status_code == 401)
two = api("POST", "webhooks", json={"name": "Busy", "may": ["requests"]}).json()
r = next((r for r in (tell({"event": "test"}, to=two["address"], ip=f"203.0.{n // 250}.{n % 250}") for n in range(485)) if r.status_code != 200), None)
check("each webhook has a limit", r is not None and r.status_code == 429 and 0 < int(r.headers["Retry-After"]) <= 60)
r = next((r for r in (tell({}, to=APP + "/hooks/x", ip="192.0.2.1, 203.0.113.9") for _ in range(485)) if r.status_code != 404), None)
check("so has each caller, for wrong addresses too", r is not None and r.status_code == 429 and same(tell({}, to=APP + "/hooks/x", ip="203.0.113.10")))
filler = json.dumps({"title": "Filler", "kind": "tv", "season": 9, "people": [], "through": []}); sql = lambda q: subprocess.run([*SQL, q], check=True, capture_output=True)
sql(f"INSERT INTO requests (id, created, dismissed, looked, data) VALUES ('zz', 1, 0, 1, '{filler}')")
for c in "abcdefghi": sql(f"INSERT INTO requests (id, created, dismissed, looked, data) SELECT CONCAT(id, '{c}'), created, dismissed, looked, data FROM requests WHERE id LIKE 'zz%'")
r = tell({"title": "One too many", "type": "tv", "season": 1}); check("a full queue asks to come back later", r.status_code == 429 and int(r.headers["Retry-After"]) > 60 and said(full) == "already_waiting" and e.get(APP + "/requests").status_code == 200)
sql("DELETE FROM requests WHERE id LIKE 'zz%'")
check("a removed webhook looks unknown, and its requests stay", post(a, "/admin/webhooks", csrf=t, do="remove", id=hid["id"]).status_code == 303 and same(tell(full)) and len(queue()) == waiting)
check("removing again finds nothing", api("DELETE", "webhooks/" + hid["id"]).status_code == 404 and api("DELETE", "webhooks/" + two["id"]).status_code == 204)
role("unknown"); check("an unknown role can't open requests", e.get(APP + "/requests").status_code == 403); role("editor")

# Artwork from someone's own computer
def picture(w, h, color):
    raw = zlib.compress(b"".join(b"\0" + bytes(color) * w for _ in range(h)))
    part = lambda t, d: struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d))
    return b"\x89PNG\r\n\x1a\n" + part(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)) + part(b"IDAT", raw) + part(b"IEND", b"")
f = [("csrf", te), ("kind", "tv"), ("season", "1"), ("f:Title", "Own art"), ("f:Category", "Television"), ("f:Season", "S01"), ("s:Air Dates", "2026-03-01"), ("e:Air Dates", "2026-04-01"), ("cover", "")]
sent = lambda path, data, file: e.post(APP + path, data=data, files={"file": ("a.png", file)}, allow_redirects=False)
x = sent("/preview", f, picture(1800, 900, (200, 90, 30))).text; art = re.search(r'name="cover_url" value="(/picture/[0-9a-f]{40})"', x).group(1)
kept = requests.get(APP + art); check("uploaded artwork shows in the preview, made smaller", f'src="{art}"' in x and kept.headers["Content-Type"] == "image/jpeg" and kept.content[:2] == b"\xff\xd8")
x = post(e, "/review", **{k: v for k, v in f if k != "cover"}, cover_url=art).text; check("it is still chosen after going back", re.search(r'value="%s" checked' % art, x) is not None and f'name="cover_url" value="{art}"' not in x)
check("only pictures are taken", sent("/preview", f, b"<svg onload=alert(1)>").status_code == 400 and sent("/preview", [("csrf", "x")] + f[1:], picture(9, 9, (1, 2, 3))).status_code == 403)
check("uploads need an editor", requests.post(APP + "/api/v1/pictures", data=picture(9, 9, (1, 2, 3))).status_code == 401)
up = api("POST", "pictures", L, data=picture(60, 30, (9, 9, 9))).json()["address"]
check("made-up pictures are refused", hand("Fake", cover="/picture/" + "a" * 40).status_code == 400 and hand("Fake", cover="/picture/../x").status_code == 400)

# Telling other apps
hooked = lambda **k: api("POST", "webhooks/outgoing", L, json=k)
disc, sink = ISS + "/api/webhooks/123456/tok3n", ISS + "/sink"
check("an outgoing webhook needs a name, an address and events", [hooked(**k).status_code for k in [{"name": "x", "address": sink, "events": []}, {"name": " ", "address": sink, "events": ["added"]}, {"name": "x", "events": ["added"]}, {"name": "x", "address": "ftp://x", "events": ["added"]}, {"name": "x", "address": "https://discord.com/channels/1/2", "events": ["added"]}]] == [400] * 5)
d1 = hooked(name="Public " + evil, address=disc, events=["added", "edited", "updated"], messages={"added": "<@&777> New: {title}"}, look="discord").json()["id"]
j1 = hooked(name="Team", address=sink, events=["added", "edited", "updated", "update_pending", "request"]).json()["id"]
gone_hook = hooked(name="Gone", address=ISS + "/sink/gone", events=["added"]).json()["id"]; answers["/sink/gone"] = 404
down = hooked(name="Down", address=ISS + "/sink/down", events=["added"]).json()["id"]; answers["/sink/down"] = 503
x = e.get(APP + "/admin/webhooks").text; listed = api("GET", "webhooks/outgoing", L).text
check("its address is never shown again", "tok3n" not in x + listed and evil not in x and "Public" in x and '"discord":true' in listed)
kept = subprocess.run([*SQL, "SELECT * FROM outgoing"], check=True, capture_output=True).stdout.decode(); check("and is encrypted", "Public" in kept and "tok3n" not in kept and "webhooks" not in kept)
told = [hand("Told *bold* @everyone", cover=art).json()["page_id"]]; undone = hand("Undone").json()["page_id"]; api("DELETE", "entries/" + undone, L)
api("PATCH", "entries/" + told[0], L, json={"values": {"Logline": "Changed at once"}})
early = len(posted); asks = api("POST", "webhooks", json={"name": "Asks", "may": ["requests"]}).json(); check("a request to be told about", said({"title": "Asked", "type": "tv", "season": 1, "person": "Sam"}, to=asks["address"]) == "queued"); api("DELETE", "webhooks/" + asks["id"])
r = api("POST", f"webhooks/outgoing/{d1}/test", L); tested = [p for p in posted if "test" in p[1]["content"]]
check("a test arrives right away, and nothing else does", r.status_code == 204 and early == 0 and len(tested) == 1 and len(posted) == 1)
check("a test says what is wrong", api("POST", f"webhooks/outgoing/{gone_hook}/test", L).status_code == 500 and "404" in api("POST", f"webhooks/outgoing/{gone_hook}/test", L).json()["error"])
for _ in range(60):
    if len(posted) >= 4 and '"paused":true' in api("GET", "webhooks/outgoing", L).text: break
    time.sleep(1)
time.sleep(2); say = lambda path: [p for p in posted if p[0] == path and p not in tested]
d, j = say("/api/webhooks/123456/tok3n"), {p[1]["event"]: p[1] for p in say("/sink")}
check("each thing is told once, and undone titles aren't", len(d) == 1 and sorted(j) == ["added", "request"] and len(say("/sink")) == 2)
m, files = d[0][1:]; card = m["embeds"][0]
check("the card links to the title and has its artwork", card["url"] == APP + "/title/" + told[0] and card["image"]["url"] == "attachment://artwork.jpg" and files["files[0]"][:2] == b"\xff\xd8" and card["description"] == "Changed at once")
check("only its author can alert people", m["allowed_mentions"] == {"parse": [], "roles": ["777"], "users": []} and m["content"].startswith("<@&777> New: Told \\*bold\\*") and "@everyone" not in m["content"] + card["title"])
check("other apps get plain facts", j["added"]["title"] == "Told *bold* @everyone" and j["added"]["season"] == 1 and j["added"]["image"] == APP + art and j["added"]["fields"]["Logline"] == "Changed at once" and j["request"]["person"] == "Sam" and j["request"]["link"] == APP + "/requests")
hooks = {h["id"]: h for h in api("GET", "webhooks/outgoing", L).json()}
check("an address that is gone pauses it, and one that is down is tried again", hooks[gone_hook]["paused"] and "404" in hooks[gone_hook]["problem"] and not hooks[down]["paused"] and "503" in hooks[down]["problem"] and "Paused the outgoing webhook “Gone”" in api("GET", "activity").text)
check("editors can change, pause and remove one", post(e, "/admin/webhooks", csrf=te, do="out-change", id=j1, name="Team 2", address="", event="added").status_code == 200 and {h["id"]: h["events"] for h in api("GET", "webhooks/outgoing", L).json()}[j1] == ["added"] and all(post(e, "/admin/webhooks", csrf=te, do=w, id=j1).status_code == 200 for w in ["out-test", "out-pause", "out-resume", "out-remove"]) and post(e, "/admin/webhooks", do="out-remove", id=d1).status_code == 403)
for h in [d1, gone_hook, down]: api("DELETE", "webhooks/outgoing/" + h, L)
left = subprocess.run([*SQL, "SELECT COUNT(*) AS n FROM outbox"], check=True, capture_output=True).stdout.decode(); check("nothing waits for removed webhooks", re.search(r"\b0\b", left) is not None and api("GET", "webhooks/outgoing", L).json() == [])
api("PUT", "page", L, json=[{"what": "@artwork"}, {"what": "@title"}]); check("artwork can be changed to an uploaded picture", api("PATCH", "entries/" + told[0], L, json={"cover": up}).status_code == 204 and up in e.get(APP + "/title/" + told[0]).text)
extra += told + [undone]
for p in extra: api("DELETE", "entries/" + p, L); api("DELETE", "trash/" + p)
for x in queue(): api("DELETE", "requests/" + x["id"], L)

# Once a week, and the card as a picture
had = {x["id"] for x in api("GET", "trackers", L).json()}; zone = datetime.timezone(datetime.timedelta(hours=-5)); start = datetime.datetime.now(zone).date()
def begins(title, days): return api("POST", "entries", L, json={"kind": "tv", "tracker": api("GET", "trackers", L).json()[0]["id"], "values": {"Title": title, "Category": "Television", "Season": "S02", "Air Dates": {"start": str(start + datetime.timedelta(days)), "end": str(start + datetime.timedelta(days + 20))}}}).json()["page_id"]
soon = [begins("Second *soon*", 3), begins("First soon", 1), begins("Too late", 9), begins("Too early", -3)]; seen = len(posted)
wd, wj = [hooked(name=n, address=ISS + a, events=["this_week"], weekly={"day": "thursday", "time": "18:30"}).json()["id"] for n, a in [("Week", "/api/webhooks/777777/week"), ("Week too", "/sink/week")]]
check("a weekly message needs a real time", [hooked(name="x", address=sink, events=["this_week"], weekly=w).status_code for w in [{"day": "monday", "time": "25:00"}, {"day": "someday", "time": "09:00"}]] == [400, 422] and next(h for h in api("GET", "webhooks/outgoing", L).json() if h["id"] == wd)["weekly"] == {"day": "thursday", "time": "18:30"})
check("its day and time can be set on the page", post(e, "/admin/webhooks", csrf=te, do="out-change", id=wd, name="Week", address="", event="this_week", day="friday", time="07:15", look="card").status_code == 200 and 'value="friday" selected' in e.get(APP + "/admin/webhooks").text)
time.sleep(2); check("it waits for its time", len(posted) == seen)
sql(f"UPDATE outgoing SET due = '{int(time.time()) - 5}' WHERE events LIKE '%this_week%'"); hooked(name="Ring", address=sink, events=["added"])
for _ in range(20):
    if len(posted) >= seen + 4: break
    time.sleep(1)
time.sleep(2); wk, wl = say("/api/webhooks/777777/week"), say("/sink/week")
check("the week's titles come as one list and then a card each", len(wk) == 3 and len(wl) == 1 and wk[0][1]["content"].startswith("Starting this week\n- ") and 0 < wk[0][1]["content"].find("First soon") < wk[0][1]["content"].find("Second \\*soon\\*") and "Too " not in wk[0][1]["content"] and not wk[0][2] and "First soon" in wk[1][1]["content"] and "Second" in wk[2][1]["content"])
png = wk[1][2].get("files[0]", b""); check("a card is a picture that links to the title", png[:4] == b"\x89PNG" and struct.unpack(">II", png[16:24]) == (850, 792) and wk[1][1]["content"] == f"[**First soon**](<{APP}/title/{soon[1]}>)" and wk[1][1]["flags"] == 4096 and "embeds" not in wk[1][1] and wk[1][1]["attachments"][0]["description"].startswith("First soon"))
check("other apps get the week in one message", [t["title"] for t in wl[0][1]["titles"]] == ["First soon", "Second *soon*"] and wl[0][1]["event"] == "this_week" and wl[0][1]["from"] == str(start))
check("the week can be sent at once", api("POST", f"webhooks/outgoing/{wj}/this-week", L).status_code == 204 and len(say("/sink/week")) == 2)
# What other apps show for a link
def tags(id): return {m[0]: unescape(m[1]) for m in re.findall(r'<meta (?:property|name)="((?:og|twitter):[^"]+)" content="([^"]*)"', requests.get(APP + "/title/" + id).text)}
v = tags(soon[0]); pic = requests.get(v["og:image"])
check("a link to a title has its card as a preview", v["og:title"] == "Second *soon* · S02" and v["og:url"] == APP + "/title/" + soon[0] and v["twitter:card"] == "summary_large_image" and pic.content[:4] == b"\x89PNG" and struct.unpack(">II", pic.content[16:24]) == (850, 792) == (int(v["og:image:width"]), int(v["og:image:height"])) and "immutable" in pic.headers["Cache-Control"])
check("its address stays while nothing changes", tags(soon[0]) == v and tags(soon[1])["og:image"] != v["og:image"])
api("PATCH", "entries/" + soon[0], L, json={"values": {"Logline": "Now with \"more\" <b>words"}}); n = tags(soon[0]); old = requests.get(v["og:image"])
check("and changes with the title", n["og:image"] != v["og:image"] and "Now with \"more\" <b>words" in n["og:image:alt"] and requests.get(n["og:image"]).content != pic.content)
check("an old address shows the present card, but not for good", old.content == requests.get(n["og:image"]).content and old.headers["Cache-Control"] == "no-store")
api("PATCH", "entries/" + soon[0], L, json={"values": {"Title": "\u7bc0\u76ee"}}); n = tags(soon[0])
check("without the letters to draw it there's no picture", "og:image" not in n and "more" in n["og:description"] and requests.get(v["og:image"]).status_code == 404)
api("PATCH", "entries/" + soon[0], L, json={"values": {"Title": "Second *soon*"}}); v = tags(soon[0])
check("no picture for titles that aren't there", [requests.get(APP + "/card/" + x).status_code for x in ["a" * 32 + "/x.png", "../x/x.png", "x/x.png"]] == [404] * 3 and "og:" not in e.get(APP + "/title/" + soon[0]).text)
wp = hooked(name="Previews", address=ISS + "/api/webhooks/888888/links", events=["this_week"], look="link").json()["id"]; links = lambda: say("/api/webhooks/888888/links")
check("the choice of previews is kept", api("PATCH", "webhooks/outgoing/" + wp, L, json={"name": "Links"}).status_code == 204 and next(h for h in api("GET", "webhooks/outgoing", L).json() if h["id"] == wp)["look"] == "link" and re.search(r'value="link" checked', e.get(APP + "/admin/webhooks").text) is not None)
check("with previews the week is one message", api("POST", f"webhooks/outgoing/{wp}/this-week", L).status_code == 204 and (time.sleep(3) or len(links()) == 1) and re.search(r"\[\*\*Second \\\*soon\\\*\*\*\]\(" + re.escape(APP) + r"/title/\w+\?card=" + v["og:image"].split("/")[-1][:-4] + r"\)", links()[0][1]["content"]) and not links()[0][2])
check("other messages have one link to preview", api("POST", f"webhooks/outgoing/{wp}/test", L).status_code == 204 and links()[1][1]["content"].count("?card=") == 1 and not links()[1][2] and "embeds" not in links()[1][1])
for n in range(3): soon.append(begins(f"Busy {n}", 2))
bz = hooked(name="Busy", address=ISS + "/api/webhooks/999999/busy", events=["this_week"], look="link").json()["id"]; busy = lambda: say("/api/webhooks/999999/busy")
check("five titles still have previews", api("POST", f"webhooks/outgoing/{bz}/this-week", L).status_code == 204 and (time.sleep(3) or len(busy()) == 1) and busy()[0][1]["content"].count("?card=") == 5)
soon.append(begins("Busy 3", 2)); api("POST", f"webhooks/outgoing/{bz}/this-week", L)
for _ in range(25):
    if len(busy()) >= 8: break
    time.sleep(1)
check("a week with more gets pictures", len(busy()) == 8 and "?card=" not in busy()[1][1]["content"] and busy()[1][1]["content"].count("/title/") == 6 and all(x[2].get("files[0]", b"")[:4] == b"\x89PNG" and "?card=" not in x[1]["content"] for x in busy()[2:]))
film = api("POST", "entries", L, json={"kind": "movie", "tracker": api("GET", "trackers", L).json()[0]["id"], "values": {"Title": "Only a film", "Category": "Movie", "Air Dates": {"start": str(start + datetime.timedelta(2)), "end": str(start + datetime.timedelta(8))}}}).json()["page_id"]; soon.append(film)
ws, wm = [hooked(name=n, address=ISS + "/sink/" + n, events=["this_week", "edited"], titles=n).json()["id"] for n in ["shows", "movies"]]; names = lambda n: [t["title"] for t in say("/sink/" + n)[-1][1]["titles"]]
check("shows and movies can go to different places", [api("POST", f"webhooks/outgoing/{w}/this-week", L).status_code for w in [ws, wm]] == [204] * 2 and names("movies") == ["Only a film"] and len(names("shows")) == 6 and "Only a film" not in names("shows"))
check("a test fits the choice, which is kept and shown", api("POST", f"webhooks/outgoing/{wm}/test", L).status_code == 204 and say("/sink/movies")[-1][1]["title"] == "Only a film" and api("PATCH", "webhooks/outgoing/" + wm, L, json={"name": "Films"}).status_code == 204 and next(h for h in api("GET", "webhooks/outgoing", L).json() if h["id"] == wm)["titles"] == "movies" and re.search(r'value="movies" checked', e.get(APP + "/admin/webhooks").text) is not None)
n = len(say("/sink/shows")); sql("UPDATE outbox SET due = 0") if api("PATCH", "entries/" + film, L, json={"values": {"Logline": "About a film"}}).status_code == 204 else None; api("PATCH", "webhooks/outgoing/" + ws, L, json={"name": "Shows"}); time.sleep(3)
check("other messages go by it too", len(say("/sink/shows")) == n and say("/sink/movies")[-1][1]["event"] == "edited")
api("DELETE", "entries/" + film, L); nothing = api("POST", f"webhooks/outgoing/{wm}/this-week", L); check("a week without movies says so", nothing.status_code == 400 and "No movies" in nothing.text)
shared = lambda html: unescape(re.search(r'<span id="share" hidden>([^<]*)</span>', html).group(1)); link = f"[Second \\*soon\\* · S02]({APP}/title/{soon[0]}?card=" + v["og:image"].split("/")[-1][:-4] + ")"
check("a title's address can be shared", f'<span id="address" hidden>{APP}/title/{soon[0]}</span>' in requests.get(APP + "/title/" + soon[0]).text)
check("a title can be shared by name", shared(requests.get(APP + "/title/" + soon[0]).text) == link == shared(e.get(APP + "/title/" + soon[0]).text))
api("PUT", "settings/browse_public", json={"value": "no"})
check("while Browse is closed there are no previews, and pictures are sent instead", requests.get(v["og:image"], allow_redirects=False).status_code == 303 and "og:" not in requests.get(APP + "/title/" + soon[0]).text and api("POST", f"webhooks/outgoing/{wp}/test", L).status_code == 204 and links()[2][2].get("files[0]", b"")[:4] == b"\x89PNG")
api("PUT", "settings/browse_public", json={"value": "yes"})
for h in api("GET", "webhooks/outgoing", L).json(): api("DELETE", "webhooks/outgoing/" + h["id"], L)
for p in soon: api("DELETE", "entries/" + p, L); api("DELETE", "trash/" + p)
# A title that runs into the next year makes that year's tracker.
for x in api("GET", "trackers", L).json(): x["id"] in had or api("DELETE", "trackers/" + x["id"], L)

# Suggestions from visitors
def suggest(ip, **k): return requests.post(APP + "/suggest", data={"kind": "tv", "id": "5", "season": "1", "name": "Sam", **k.pop("data", {})}, headers={"X-Forwarded-For": ip, **k}, allow_redirects=False)
check("visitors can suggest titles", "Suggest a title" in requests.get(APP + "/").text and requests.get(APP + "/suggest").status_code == 200 and "Suggest a title" in e.get(APP + "/suggest").text)
check("but not from another site", suggest("203.0.112.1", **{"Sec-Fetch-Site": "cross-site"}).status_code == 403 and suggest("203.0.112.1", data={"kind": "person"}).status_code == 404 and suggest("203.0.112.1", data={"season": "x"}).status_code == 400)
r = [suggest("203.0.112.2") for _ in range(11)]; check("nor without end", all(x.status_code != 429 for x in r[:10]) and r[10].status_code == 429 and int(r[10].headers["Retry-After"]) > 60 and suggest("203.0.112.3").status_code != 429)
check("weeks start on a Sunday, or any other day", api("GET", "settings").json()["week_start"] == "sunday" and post(a, "/admin/settings", csrf=t, do="week_start", value="monday").status_code == 303 and api("GET", "settings").json()["week_start"] == "monday" and api("PUT", "settings/week_start", json={"value": "someday"}).status_code == 404 and post(e, "/admin/settings", csrf=te, do="week_start", value="friday").status_code == 403 and api("PUT", "settings/week_start", json={"value": "sunday"}).status_code == 204)
check("only administrators can turn suggestions off", post(e, "/admin/settings", csrf=te, do="suggestions", value="no").status_code == 403 and post(a, "/admin/settings", csrf=t, do="suggestions", value="no").status_code == 303 and api("GET", "settings").json()["suggestions"] is False)
check("then there's nothing to see or send", "Suggest a title" not in requests.get(APP + "/").text and requests.get(APP + "/suggest").status_code == 404 and requests.get(APP + "/suggest/tv/5").status_code == 404 and suggest("203.0.112.4").status_code == 404)
check("and they can be turned on again", api("PUT", "settings/suggestions", json={"value": "yes"}).status_code == 204 and requests.get(APP + "/suggest").status_code == 200 and api("PUT", "settings/suggestions", json={"value": "maybe"}).status_code == 404)
check("suggesting over the API needs a key", requests.post(APP + "/api/v1/requests", json={"kind": "tv", "tmdb_id": 5}).status_code == 401)

# Notion stays available as the way back
check("no way back without a key", api("PUT", "titles-in", json={"in_app": False}).status_code == 400)
api("PUT", "settings/notion_token", json={"value": "none"})
check("Notion is only kept in step when titles came from it", api("GET", "notion").json()["state"] == "never" and api("POST", "notion").status_code == 400)
check("nor while a year exists only here", api("PUT", "titles-in", json={"in_app": False}).status_code == 400)
api("DELETE", "entries/" + pid, L); api("DELETE", "trackers/" + y26, L)
y27 = api("POST", "years/2027", L, json={}).json()[0]["id"]
check("titles outlive their year", api("POST", "trash/" + pid, L).status_code == 204 and [x["page_id"] for x in api("GET", "entries?tracker=" + y27, L).json()] == [pid])
api("DELETE", "entries/" + pid, L); api("DELETE", "trackers/" + y27, L)
check("Notion can be used again, and Browse stays open", api("PUT", "titles-in", json={"in_app": False}).status_code == 204 and requests.get(APP + "/", allow_redirects=False).status_code == 200 and requests.get(APP + "/title/" + "a" * 32).status_code == 404 and requests.get(APP + "/add", allow_redirects=False).status_code == 303 and inside(e))
check("closing it works there too", api("PUT", "settings/browse_public", json={"value": "no"}).status_code == 204 and requests.get(APP + "/", allow_redirects=False).status_code == 303 and api("PUT", "settings/browse_public", json={"value": "yes"}).status_code == 204)
check("Notion can't be turned off while titles are in it", api("DELETE", "notion").status_code == 400 and post(a, "/admin/titles", csrf=t, do="off").status_code == 400)
check("layout belongs to the app's own storage", api("GET", "views", L).status_code == 400 and e.get(APP + "/admin/layout").status_code == 400)
r = api("POST", "trackers", L, json={"link": "https://team.notion.site/2026showtracker", "year": 2026})
check("a public address explains itself", r.status_code == 400 and "public web address" in r.text)
check("listing available trackers needs a key", requests.get(APP + "/api/v1/trackers/available").status_code == 401)
check("unknown trackers are refused", api("DELETE", "trackers/x", L).status_code == 404 and api("POST", "trackers/x/main", L).status_code == 404 and api("POST", "trackers", L, json={"link": "x", "year": 1}).status_code == 400)
who = api("POST", "people", json={"email": "Via@Example.com"}).json(); row = lambda i: next((p for p in api("GET", "people").json() if p["id"] == i), None)
check("the API can add people", who["invitation"] is None and row(who["id"])["email"] == "via@example.com" and not row(who["id"])["admin"])
check("the API can change roles", api("PATCH", "people/" + who["id"], json={"admin": True}).status_code == 204 and row(who["id"])["admin"])
me = next(p["id"] for p in api("GET", "people").json() if p["email"] == "admin@example.com")
check("a key can't lock its owner out", api("DELETE", "people/" + me).status_code == 400 and api("PATCH", "people/" + me, json={"admin": False}).status_code == 400)
check("the API can remove people", api("DELETE", "people/" + who["id"]).json() == {"warning": None} and row(who["id"]) is None)
check("secrets are never listed", set(api("GET", "settings").json()["keys"][0]) == {"name", "saved", "pinned"} and api("PUT", "settings/app_key", json={"value": "x"}).status_code == 404)
check("a caller can't choose a file", api("POST", "storage", json={"url": "sqlite:///data/x.db"}).status_code == 400)
check("edits keep the values before and after", any(c.get("before") is not None and c["after"] == "Changed once" for x in api("GET", "activity").json() for c in x["changes"] if c["field"] == "Logline") and "Changed once" in a.get(APP + "/admin/activity").text)
check("API changes are logged", any("via@example.com" in x["what"] for x in api("GET", "activity").json()))
if INVITES:
    r = api("POST", "people", json={"email": "link@example.com", "invite": "link"}).json()
    check("the API can invite", r["invitation"]["link"].startswith(ISS) and not r["invitation"]["emailed"] and row(r["id"])["invited_until"])
    check("the API can email and cancel an invitation", api("POST", f"people/{r['id']}/invitation", json={"email": True}).json()["emailed"] and api("DELETE", f"people/{r['id']}/invitation").status_code == 204 and not invites)
    api("DELETE", "people/" + r["id"]); mailed.clear()
subprocess.run([*SQL, "UPDATE users SET role = 'unknown' WHERE email = 'admin@example.com'"], check=True, capture_output=True)
check("an unknown role's key can only read", api("GET", "logos").status_code == 200 and api("PUT", "logos/Hulu", data=png).status_code == 403 and api("PATCH", "entries/" + "a" * 32, json={}).status_code == 403)
subprocess.run([*SQL, "UPDATE users SET role = 'editor' WHERE email = 'admin@example.com'"], check=True, capture_output=True)
check("a full key stops being full with its owner", api("GET", "people").status_code == 403)
subprocess.run([*SQL, "UPDATE users SET role = 'admin' WHERE email = 'admin@example.com'"], check=True, capture_output=True)
for k in api("GET", "keys").json():
    if k["name"] == "everyday": check("the API can revoke a key", api("DELETE", "keys/" + k["id"]).status_code == 204 and api("GET", "me", L).status_code == 401)

# The provider ends sessions
full = {"sub": "ed", "sid": "e1"}
check("forged notice refused", notice(full, key=ROGUE) == 400 and inside(e))
check("notice without event refused", notice({**full, "events": {}}) == 400 and inside(e))
check("notice with nonce refused", notice({**full, "nonce": "n"}) == 400 and inside(e))
check("old notice refused", notice({**full, "iat": time.time() - 3600}) == 400 and inside(e))
check("notice for another app refused", notice({**full, "aud": "other"}) == 400 and inside(e))
check("other session unaffected", notice({**full, "sid": "zz"}) == 200 and inside(e))
check("session ended by provider", notice(full) == 200 and not inside(e) and inside(a))
e, _ = login("ed", sid="e2"); e2, _ = login("ed", sid="e3")
check("all sessions ended by person", notice({"sub": "ed"}) == 200 and not inside(e) and not inside(e2))

# The provider blocks someone without sending a notice
e, _ = login("ed", sid="e4"); age(400); check("recheck keeps valid people", inside(e))
tokens.clear(); age(400); check("expired token is renewed", inside(e) and inside(e))
people["ed"]["active"] = False; check("still cached before the recheck", inside(e))
age(400); check("recheck ends blocked sessions", not inside(e))
people["ed"]["active"] = True; e, _ = login("ed", sid="e5")
srv.shutdown(); srv.server_close(); age(400); check("short provider outage tolerated", inside(e))
age(1500); check("long outage ends sessions", not inside(e))
srv = ThreadingHTTPServer(("127.0.0.1", PORT), Provider); threading.Thread(target=srv.serve_forever, daemon=True).start()

# The app removes someone
e, _ = login("ed", sid="e6"); a, _ = login("admin", sid="a2"); t = token(a)
ed = re.findall(r'name="id" value="(\w+)"', a.get(APP + "/admin/people").text)[0]
check("removal signs out at once", post(a, "/admin/people", csrf=t, do="remove", id=ed).status_code == 303 and not inside(e))
s, r = login("ed"); check("removed person stays out", r.status_code == 403)

# The server's own name, logo and colors
theme = lambda: requests.get(APP + "/assets/theme.css"); front = lambda: requests.get(APP + "/login").text
looks = {"name": "Night Owls", "background": "#f6f3ec", "accent": "#7a1f2b", "highlight": "#8a4b00"}
check("a new server has a plain look", "Show Tracker" in front() and "Lorehounds" not in front() and "#01343b" in theme().text and requests.get(APP + "/assets/logo.png").status_code == 404 and requests.get(APP + "/assets/icon.svg").headers["Content-Type"] == "image/svg+xml")
form = lambda s, tok, do, files=None, **k: s.post(APP + "/admin/branding", data={"csrf": tok, "do": do, **looks, **k}, files=files or {"logo": ("", b""), "icon": ("", b"")}, allow_redirects=False).status_code
r = form(a, t, "save", {"logo": ("x.png", png), "icon": ("y.png", png)}); shown = requests.get(APP + "/assets/logo.png")
check(f"the look can be changed, and everyone sees it {r}", r == 303 and "Night Owls" in front() and "color-scheme: light" in theme().text and shown.content[:4] == b"\x89PNG" and requests.get(APP + "/assets/icon.png").status_code == 200)
check("branding needs a token", form(a, "x", "save") == 403)
check("strangers can't change branding", form(requests.Session(), t, "save") in (303, 401, 403) and "Night Owls" in front())
was = theme().text
check("nothing can be slipped into the stylesheet", all(form(a, t, "save", **{k: v}) == 400 for k in ["background", "accent", "highlight"] for v in ["#01343b;}body{display:none}", "red", "url(//x.test)"]) and theme().text == was)
check("unreadable colors are refused", form(a, t, "save", background="#808080") == 400 and form(a, t, "save", accent=looks["background"]) == 400 and theme().text == was)
check("names are written out safely", api("PUT", "branding", json={**looks, "name": "<b>Owls"}).status_code == 204 and "&lt;b&gt;Owls" in front() and "<b>Owls" not in front())
check("a bad picture changes nothing", form(a, t, "save", {"logo": ("x.svg", b"<svg onload=alert(1)>")}, name="Other") == 400 and "Other" not in front() and requests.get(APP + "/assets/logo.png").content == shown.content)
q = {k: looks[k] for k in ["background", "accent", "highlight"]}
check("colors can be tried out", "#123456" in a.get(APP + "/admin/branding/theme.css", params={**q, "background": "#123456", "accent": "#ffffff", "highlight": "#ffcc88"}).text and a.get(APP + "/admin/branding/theme.css", params={**q, "accent": "x"}).status_code == 400 and theme().text == was and requests.get(APP + "/admin/branding/theme.css", params=q, allow_redirects=False).status_code == 303)
check("the API does the same", api("GET", "branding").json() == {**looks, "name": "<b>Owls", "logo": True, "icon": True} and api("DELETE", "branding/logo").status_code == 204 and api("PUT", "branding/icon", data=b"x").status_code == 400 and api("PUT", "branding/other", data=png).status_code in (400, 404))
check("without a logo there is the name", requests.get(APP + "/assets/logo.png").status_code == 404 and '<span class="name">' in requests.get(APP + "/").text)
check("the colors can be reset", form(a, t, "no-icon") == 303 and form(a, t, "reset") == 303 and "#01343b" in theme().text and api("GET", "branding").json()["name"] == "<b>Owls" and api("GET", "branding").json()["icon"] is False)

# Custom logos survive, and sign-out really ends the session
png = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==")
old = a.get(APP + "/logo/Netflix").content
r = a.post(APP + "/admin/logos", data={"csrf": t, "platform": "Netflix"}, files={"file": ("x.png", png)}, allow_redirects=False)
new = a.get(APP + "/logo/Netflix").content; check("custom logo is used", r.status_code == 303 and new != old and new[:4] == b"\x89PNG")
check("logo upload needs a token", a.post(APP + "/admin/logos", data={"platform": "Netflix"}, files={"file": ("x.png", png)}).status_code == 403)
a.post(APP + "/admin/logos", data={"csrf": t, "platform": "Netflix", "reset": "yes"}, files={"file": ("", b"")})
check("removing a custom logo works", a.get(APP + "/logo/Netflix").content == old)
# Invitations
def person(email):
    row = next((x for x in a.get(APP + "/admin/people").text.split("<li") if email + " " in x), "")
    return row, (re.findall(r'name="id" value="(\w+)"', row) or [""])[0]
add = lambda email, how: post(a, "/admin/people", csrf=t, do="add", email=email, role="editor", invite=how)
if not INVITES:
    r = add("g0@example.com", "link")
    check("without a provider, adding still works", r.status_code == 303 and "hasn" in person("g0@example.com")[0])
    check("without a provider, no invite button", 'value="invite"' not in person("g0@example.com")[0])
    check("without a provider, inviting is refused", post(a, "/admin/people", csrf=t, do="invite", id=person("g0@example.com")[1]).status_code == 400)
else:
    ak = INVITES == "authentik"
    link = lambda i: ISS + (f"/if/flow/join/?itoken={i}" if ak else f"/st/T{i}")
    r = add("G1@Example.com", "link"); one = next(iter(invites), "")
    check("adding someone shows their link", r.status_code == 200 and link(one) in r.text and not mailed)
    check("the key never reaches the page", "inv1te" not in r.text and r.headers["Cache-Control"] == "no-store")
    b = invites[one]
    check("invitation is limited", (b["single_use"] and b["flow"] == "f10w" and b["fixed_data"] == {"email": "g1@example.com", "username": "g1@example.com"}) if ak else (b["usageLimit"] == 1 and b["userGroupIds"] == ["gr0up"] and b["ttl"] == "72h"))
    row, who = person("g1@example.com")
    check("the link is shown once", "invited until" in row and one not in a.get(APP + "/admin/people").text)
    kept = subprocess.run([*SQL, "SELECT remote FROM invites"], check=True, capture_output=True).stdout.decode()
    check("the stored invitation is sealed", len(kept) > 40 and one not in kept)
    r = post(a, "/admin/people", csrf=t, do="invite", id=who); two = next(iter(invites), "")
    check("a new invitation replaces the old one", len(invites) == 1 and two != one and link(two) in r.text)
    check("cancelling works", post(a, "/admin/people", csrf=t, do="cancel", id=who).status_code == 303 and not invites and "invited until" not in person("g1@example.com")[0])
    r = add("g2@example.com", "email"); check("invitations can be emailed", mailed == [["g2@example.com"]] and "being emailed" in r.text)
    old = list(invites); r = post(a, "/admin/people", csrf=t, do="email", id=person("g2@example.com")[1])
    check("an invitation can be emailed again", mailed == [["g2@example.com"]] * 2 and "being emailed" in r.text and len(invites) == 1 and list(invites) != old)
    broken.add("DELETE"); r = post(a, "/admin/people", csrf=t, do="remove", id=person("g2@example.com")[1]); broken.clear()
    check("a broken provider can't stop a removal", "couldn" in r.text and not person("g2@example.com")[1])
    broken.add("POST"); r = add("g3@example.com", "link"); broken.clear()
    check("a failed invitation still adds the person", "not invited" in r.text and "secret detail" not in r.text and person("g3@example.com")[1])
    if ak:
        broken.add("mail"); r = add("g4@example.com", "email"); broken.clear()
        check("a failed email still gives the link", "be emailed" in r.text and "itoken=" in r.text)
    n = len(invites); r = add("g5@example.com", "none"); check("inviting is optional", r.status_code == 303 and len(invites) == n)
    post(a, "/admin/people", csrf=t, do="invite", id=who); g, r = login("g1"); check("an invited person gets in", inside(g))
    check("people who signed in can't be invited", post(a, "/admin/people", csrf=t, do="invite", id=who).status_code == 400)
    n = len(invites); tg = token(g, "/")
    check("editors can't invite", post(g, "/admin/people", csrf=tg, do="add", email="x@example.com", role="admin", invite="link").status_code == 403 and len(invites) == n)
    check("inviting needs a token", post(a, "/admin/people", do="invite", id=person("g3@example.com")[1]).status_code == 403 and len(invites) == n)

cookies = dict(a.cookies); r = post(a, "/logout", csrf=t)
check("sign-out ends the session", r.headers["Location"].startswith(ISS + "/end") and requests.get(APP + "/updates", cookies=cookies, allow_redirects=False).status_code == 303)

# Last, because it uses up what this administrator may ask for. Twice the limit, in case a new minute starts half way.
paced = False
r = next((r for r in (api("GET", "me") for _ in range(485)) if r.status_code != 200), None)
check("too many requests are refused, with when to come back", r is not None and r.status_code == 429 and 0 < int(r.headers["Retry-After"]) <= 60)

print(f"{passed} passed, {failed} failed")
sys.exit(bool(failed))
