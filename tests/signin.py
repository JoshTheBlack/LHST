"""Sign-in, revocation and access tests against a running container, using a fake provider.

Usage: python tests/signin.py <app address> <sql command...>
The app must use OIDC_ISSUER=http://host.docker.internal:47913, OIDC_CLIENT_ID=app,
OIDC_CLIENT_SECRET=s3cret and ADMIN_EMAILS=admin@example.com with an empty database.
The SQL command receives one statement as its last argument; it is used to age sessions.
"""
import base64, hashlib, json, re, subprocess, sys, threading, time, uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

import jwt, requests
from cryptography.hazmat.primitives.asymmetric import rsa

APP, SQL = sys.argv[1], sys.argv[2:]
ISS = "http://host.docker.internal:47913"
KEY, ROGUE = (rsa.generate_private_key(65537, 2048) for _ in range(2))
codes, people, tokens, refreshes = {}, {}, {}, {}
EVENT = {"http://schemas.openid.net/event/backchannel-logout": {}}


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *a): pass

    def reply(self, code, body):
        b = json.dumps(body).encode()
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

    def do_POST(self):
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

def inside(s): return s.get(APP + "/", allow_redirects=False).status_code == 200
def token(s, path="/admin/people"): return re.search(r'name="csrf" value="([^"]+)"', s.get(APP + path).text).group(1)
def notice(claims, **k):
    base = {"iss": ISS, "aud": "app", "iat": time.time(), "jti": uuid.uuid4().hex, "events": EVENT}; base.update(claims)
    return requests.post(APP + "/auth/backchannel-logout", data={"logout_token": sign({k: v for k, v in base.items() if v is not None}, **k)}).status_code
def age(seconds): subprocess.run([*SQL, f"UPDATE sessions SET checked = checked - {seconds}"], check=True, capture_output=True)

srv = ThreadingHTTPServer(("127.0.0.1", 47913), Provider); threading.Thread(target=srv.serve_forever, daemon=True).start()

# Nothing is open without signing in
for path in ["/", "/admin/people", "/admin/settings", "/add/movie/1", "/logo/Netflix"]:
    check("closed: " + path, requests.get(APP + path, allow_redirects=False).status_code == 303)
for path in ["/api/v1/me", "/api/v1/entries", "/api/v1/search?q=x"]:
    check("closed: " + path, requests.get(APP + path).status_code == 401)
check("save is closed", requests.post(APP + "/save", data={}, allow_redirects=False).status_code == 303)

# Forged and broken sign-ins
bad = {"wrong nonce": {"tamper": {"nonce": "x"}}, "wrong audience": {"tamper": {"aud": "other"}}, "wrong issuer": {"tamper": {"iss": "http://evil"}}, "expired": {"tamper": {"exp": time.time() - 900}},
       "wrong state": {"state": "x"}, "unknown signer": {"key": ROGUE}, "secret-signed token": {"key": "s3cret", "alg": "HS256"}, "unverified email": {"verified": False}}
for name, args in bad.items():
    s, r = login("admin", **args)
    check("refused: " + name, r.status_code >= 400 and not inside(s))
s, r = login("stranger"); check("refused: not on the list", r.status_code == 403 and not inside(s))

# A real sign-in
a, r = login("admin")
check("sign-in works", r.status_code == 303 and r.headers["Location"] == "/admin/people" and inside(a))
check("cookie is protected", "HttpOnly" in r.headers["Set-Cookie"] and "SameSite=Lax" in r.headers["Set-Cookie"])
s, r = login("impostor", email="admin@example.com"); check("a second account can't take over an email", r.status_code == 403)
h = a.get(APP + "/").headers; check("no scripts allowed", "default-src 'none'" in h["Content-Security-Policy"] and "script-src" not in h["Content-Security-Policy"])
check("off-site return refused", "evil" not in requests.get(APP + "/login?next=//evil.test").text)

# Cross-site requests and roles
post = lambda s, path, **d: s.post(APP + path, data=d, allow_redirects=False)
check("form without token refused", post(a, "/admin/people", do="add", email="x@example.com").status_code == 403)
t = token(a)
check("other origin refused", a.post(APP + "/admin/people", data={"csrf": t, "do": "add", "email": "x@example.com"}, headers={"Origin": "https://evil.test"}).status_code == 403)
check("person added", post(a, "/admin/people", csrf=t, do="add", email="Ed@Example.com", role="editor").status_code == 303)
evil = "<script>alert(1)</script>"
e, r = login("ed", sid="e1", tamper={"name": evil}); check("invited person gets in", inside(e))
check("names are escaped", evil not in a.get(APP + "/admin/people").text and "&lt;script&gt;" in a.get(APP + "/admin/people").text)
check("editor can't open admin pages", e.get(APP + "/admin/people").status_code == 403)
check("editor can't post admin forms", post(e, "/admin/people", csrf=token(e, "/"), do="add", email="y@example.com", role="admin").status_code == 403)
check("another person's token refused", post(a, "/admin/people", csrf=token(e, "/"), do="add", email="y@example.com").status_code == 403)
check("SQL text is only text", post(a, "/admin/people", csrf=t, do="remove", id="' OR '1'='1").status_code == 400 and inside(e))

# API keys
html = post(a, "/admin/keys", csrf=t, do="add", name="test", days="30").text
key = re.search(r"lhst_[\w-]+", html).group(0); H = {"Authorization": "Bearer " + key}
check("key works", requests.get(APP + "/api/v1/me", headers=H).json()["admin"] is True)
check("key is shown once", key not in a.get(APP + "/admin/keys").text)
check("key can't open pages", requests.get(APP + "/admin/people", headers=H, allow_redirects=False).status_code == 303)
check("cookie can't use the API", a.get(APP + "/api/v1/me").status_code == 401)
check("wrong key refused", requests.get(APP + "/api/v1/me", headers={"Authorization": "Bearer lhst_x"}).status_code == 401)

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
srv = ThreadingHTTPServer(("127.0.0.1", 47913), Provider); threading.Thread(target=srv.serve_forever, daemon=True).start()

# The app removes someone
e, _ = login("ed", sid="e6"); a, _ = login("admin", sid="a2"); t = token(a)
ed = re.findall(r'name="id" value="(\w+)"', a.get(APP + "/admin/people").text)[0]
check("removal signs out at once", post(a, "/admin/people", csrf=t, do="remove", id=ed).status_code == 303 and not inside(e))
s, r = login("ed"); check("removed person stays out", r.status_code == 403)

# Custom logos survive, and sign-out really ends the session
png = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==")
old = a.get(APP + "/logo/Netflix").content
r = a.post(APP + "/admin/logos", data={"csrf": t, "platform": "Netflix"}, files={"file": ("x.png", png)}, allow_redirects=False)
new = a.get(APP + "/logo/Netflix").content; check("custom logo replaces the original", r.status_code == 303 and new != old and new[:4] == b"\x89PNG")
check("logo upload needs a token", a.post(APP + "/admin/logos", data={"platform": "Netflix"}, files={"file": ("x.png", png)}).status_code == 403)
a.post(APP + "/admin/logos", data={"csrf": t, "platform": "Netflix", "reset": "yes"}, files={"file": ("", b"")})
check("reset restores the original", a.get(APP + "/logo/Netflix").content == old)
cookies = dict(a.cookies); r = post(a, "/logout", csrf=t)
check("sign-out ends the session", r.headers["Location"].startswith(ISS + "/end") and requests.get(APP + "/", cookies=cookies, allow_redirects=False).status_code == 303)

print(f"{passed} passed, {failed} failed")
sys.exit(bool(failed))
