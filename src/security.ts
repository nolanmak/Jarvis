// src/security.ts — dashboard hardening for issue #297.
//
// The dashboard approves + sends mail on the operator's behalf. It previously
// bound 0.0.0.0 with no auth, no CSRF/Origin checks, and no CSP, so any local
// process — or any web page the operator visited (DNS-rebinding / CSRF) — could
// drive approve-send, rewrite recipients, or write provider credentials.
//
// This module centralizes the defenses so both entrypoints (src/index.ts and
// src/dashboard-server.ts) and both routers (UI + /api/v1) share one
// implementation:
//
//   - getBindHost():        bind 127.0.0.1 by default, AUGMENTAGENT_BIND_HOST knob;
//                           refuses non-loopback unless AUGMENTAGENT_ALLOW_PUBLIC_BIND=1.
//   - getDashboardPort():   single source for the port.
//   - resolveApiKey():      fail-closed local mode — load or generate+persist a
//                           key on first run and log it once.
//   - requireAuth:          local browser access; key/session for other clients,
//                           or key/Access JWT when Access mode is on (#2708).
//   - loginHandler:         exchanges a valid key for a session cookie (off in
//                           Access mode).
//   - hostOriginGuard:      Host allow-list (anti DNS-rebinding) + Origin/Referer
//                           allow-list on state-changing methods (anti CSRF).
//   - contentSecurityPolicy: strict CSP header.

import { createHmac, randomBytes, timingSafeEqual } from "crypto";
import type { Request, Response, NextFunction } from "express";
import { getConfig, setConfig } from "./db";
import { accessConfigFromEnv, jwtKid, JwksCache, JwksUnavailableError, verifyAccessJwt, type AccessConfig } from "./web/cfAccess";

export const MODE = (process.env.MODE || "local").toLowerCase();

const DEFAULT_HOST = "127.0.0.1";
const SESSION_COOKIE = "augmentagent_session";
const SESSION_TTL_MS = 12 * 60 * 60 * 1000; // 12h
const CONFIG_API_KEY = "dashboard_api_key";
const CONFIG_SESSION_SECRET = "dashboard_session_secret";

export function getDashboardPort(): number {
  return parseInt(process.env.DASHBOARD_PORT || "3000", 10);
}

/** Bind 127.0.0.1 by default. A non-loopback AUGMENTAGENT_BIND_HOST throws
 *  unless AUGMENTAGENT_ALLOW_PUBLIC_BIND=1 is set. */
// D8: cloudflared reaches the app over loopback, so a non-loopback bind is a
// config mistake that exposes the dashboard to the LAN. Fail loudly at startup.
function isLoopbackHost(host: string): boolean {
  if (host.toLowerCase() === "localhost" || host === "::1") return true;
  const octets = host.split(".");
  return (
    octets.length === 4 &&
    octets[0] === "127" &&
    octets.every((o) => /^\d{1,3}$/.test(o) && Number(o) <= 255)
  );
}

export function getBindHost(): string {
  const host = process.env.AUGMENTAGENT_BIND_HOST || DEFAULT_HOST;
  if (isLoopbackHost(host) || process.env.AUGMENTAGENT_ALLOW_PUBLIC_BIND === "1") {
    return host;
  }
  throw new Error(
    `Refusing to bind non-loopback host "${host}". Set AUGMENTAGENT_BIND_HOST to ` +
      `127.0.0.1 (or ::1/localhost), or set AUGMENTAGENT_ALLOW_PUBLIC_BIND=1 to override.`
  );
}

// --- API key: fail-closed local mode -------------------------------------
//
// Resolution order:
//   1. AUGMENTAGENT_API_KEY env (operator-provided, also used in split mode).
//   2. Persisted key in the DB config table (generated on a prior run).
//   3. Generate a fresh key, persist it, and log it once.
//
// Remote and machine clients use this key; local browsers are admitted below.
let cachedApiKey: string | null = null;

export function resolveApiKey(): string {
  if (cachedApiKey) return cachedApiKey;

  const envKey = (process.env.AUGMENTAGENT_API_KEY || "").trim();
  if (envKey) {
    cachedApiKey = envKey;
    return cachedApiKey;
  }

  const persisted = (getConfig(CONFIG_API_KEY) || "").trim();
  if (persisted) {
    cachedApiKey = persisted;
    return cachedApiKey;
  }

  const generated = randomBytes(32).toString("hex");
  setConfig(CONFIG_API_KEY, generated);
  cachedApiKey = generated;
  // Log ONCE so the operator can copy it. This is the only place the key is
  // printed; subsequent runs read it back from the DB silently.
  console.log(
    "\n========================================================================\n" +
      "[security] No AUGMENTAGENT_API_KEY set — generated and persisted one.\n" +
      `[security] Dashboard API key: ${generated}\n` +
      "[security] Use it as `Authorization: Bearer <key>` or log in at /login.\n" +
      "[security] Set AUGMENTAGENT_API_KEY to override.\n" +
      "========================================================================\n"
  );
  return cachedApiKey;
}

function sessionSecret(): string {
  const existing = (getConfig(CONFIG_SESSION_SECRET) || "").trim();
  if (existing) return existing;
  const secret = randomBytes(32).toString("hex");
  setConfig(CONFIG_SESSION_SECRET, secret);
  return secret;
}

function constantTimeEqual(a: string, b: string): boolean {
  const ab = Buffer.from(a);
  const bb = Buffer.from(b);
  if (ab.length !== bb.length) return false;
  return timingSafeEqual(ab, bb);
}

// --- Signed session cookie (browser auth) --------------------------------
//
// A browser navigating to the UI can't send an Authorization header, so the
// operator logs in once (POST /login with the key) and receives an HMAC-signed,
// HttpOnly, SameSite=Strict cookie scoped to localhost. Format: <expiry>.<sig>.
function signSession(expiry: number): string {
  const sig = createHmac("sha256", sessionSecret())
    .update(String(expiry))
    .digest("hex");
  return `${expiry}.${sig}`;
}

function verifySession(token: string): boolean {
  const dot = token.indexOf(".");
  if (dot <= 0) return false;
  const expiryStr = token.slice(0, dot);
  const sig = token.slice(dot + 1);
  const expiry = parseInt(expiryStr, 10);
  if (!Number.isFinite(expiry) || expiry < Date.now()) return false;
  const expected = createHmac("sha256", sessionSecret())
    .update(expiryStr)
    .digest("hex");
  return constantTimeEqual(sig, expected);
}

function parseCookies(header: string | undefined): Record<string, string> {
  const out: Record<string, string> = {};
  if (!header) return out;
  for (const part of header.split(";")) {
    const eq = part.indexOf("=");
    if (eq < 0) continue;
    const k = part.slice(0, eq).trim();
    const v = part.slice(eq + 1).trim();
    if (k) out[k] = decodeURIComponent(v);
  }
  return out;
}

function bearerToken(req: Request): string | null {
  const h = req.header("authorization") || "";
  if (h.toLowerCase().startsWith("bearer ")) return h.slice(7).trim();
  // Back-compat: the machine API + CLI historically used x-api-key.
  const x = req.header("x-api-key");
  return x ? x.trim() : null;
}

/** Admit a browser on this machine without a manual key exchange. Check the
 * actual socket, never Express's proxy-derived IP. Fetch Metadata cannot be
 * supplied by scripts on another site. Host/Origin guards still run first. */
function isLocalBrowser(req: Request): boolean {
  if (MODE !== "local") return false;
  const peer = req.socket?.remoteAddress;
  if (!["127.0.0.1", "::1", "::ffff:127.0.0.1"].includes(peer || "")) return false;
  if (Object.keys(req.headers).some(h => h === "forwarded" || h.startsWith("x-forwarded-"))) return false;
  const host = (req.header("host") || "").toLowerCase();
  const port = getDashboardPort();
  if (!["localhost", "127.0.0.1", "[::1]", `localhost:${port}`, `127.0.0.1:${port}`, `[::1]:${port}`].includes(host)) return false;
  const site = req.header("sec-fetch-site");
  if (site === "none") {
    return req.method === "GET" && req.header("sec-fetch-mode") === "navigate" && req.header("sec-fetch-dest") === "document";
  }
  if (site !== "same-origin") return false;
  const origin = req.header("origin");
  if (origin && hostOf(origin) !== host) return false;
  const referer = req.header("referer");
  if (referer && hostOf(referer) !== host) return false;
  return true;
}

// --- Access mode (spec D6) -------------------------------------------------
//
// When AUGMENTAGENT_CF_ACCESS_{AUD,TEAM_DOMAIN,EMAILS} are all set, a request
// needs a valid Cf-Access-Jwt-Assertion, the API key, or the loopback admit.
// The session cookie and /login are off. Partial config refuses to start.

/** True when Access mode is on (all AUGMENTAGENT_CF_ACCESS_* set). */
export function accessModeEnabled(): boolean {
  return accessConfigFromEnv(process.env) !== null;
}

/** Call at startup; throws on partial Access config. */
export function assertAccessConfig(): void {
  accessConfigFromEnv(process.env);
}

let accessJwks: { teamDomain: string; cache: JwksCache } | null = null;

function jwksFor(teamDomain: string): JwksCache {
  if (!accessJwks || accessJwks.teamDomain !== teamDomain) {
    accessJwks = { teamDomain, cache: new JwksCache({ teamDomain }) };
  }
  return accessJwks.cache;
}

/** Drop cached Access keys (tests). */
export function resetAccessJwksCache(): void {
  accessJwks = null;
}

/** Why a presented Access token was refused (for the log and the 403 page). */
interface AccessRejection {
  reason: string;
  email?: string;
}

// One log line per reason per window: a redirect loop or a scanner replaying a
// bad token must not flood stderr.
const REJECT_LOG_WINDOW_MS = 10_000;
const rejectLoggedAt = new Map<string, number>();

function logAccessRejection(req: Request, why: AccessRejection): void {
  const now = Date.now();
  const last = rejectLoggedAt.get(why.reason) ?? 0;
  if (now - last < REJECT_LOG_WINDOW_MS) return;
  rejectLoggedAt.set(why.reason, now);
  const who = why.email ? ` email=${why.email}` : "";
  console.warn(`[security] Access token rejected: reason=${why.reason}${who} ${req.method} ${req.path}`);
}

/** Reset the rejection log throttle (tests). */
export function resetAccessRejectLog(): void {
  rejectLoggedAt.clear();
}

const REJECT_PAGE_REASONS: Record<string, string> = {
  email: "this email is not on Jarvis's allow list (AUGMENTAGENT_CF_ACCESS_EMAILS)",
  aud: "the token is for a different Access application (AUGMENTAGENT_CF_ACCESS_AUD)",
  iss: "the token comes from a different Access team (AUGMENTAGENT_CF_ACCESS_TEAM_DOMAIN)",
  signature: "the token signature did not verify",
  unknown_kid: "the token was signed with a key Access does not publish",
  alg: "the token uses an unexpected algorithm",
  malformed: "the token is malformed",
};

function htmlEscape(s: string): string {
  return s.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]!);
}

/** A rejected top-level navigation goes to the Access login; everything else
 *  (API, htmx, SSE) gets 401 JSON so the page can reload through the login.
 *  When Access already admitted the browser but Jarvis refuses its token
 *  (`why` set, other than an expired token), a redirect would just come
 *  straight back: an endless loop. The navigation gets a 403 page that says
 *  why instead, and the refusal is logged. */
function rejectAccess(req: Request, res: Response, cfg: AccessConfig, why?: AccessRejection): void {
  if (why) logAccessRejection(req, why);
  const navigate =
    req.header("sec-fetch-mode") === "navigate" &&
    !req.header("hx-request") &&
    !(req.header("accept") || "").includes("text/event-stream");
  const renewable = !why || why.reason === "expired" || why.reason === "not_yet_valid";
  if (navigate && renewable) {
    const host = (req.header("host") || "").toLowerCase();
    res.redirect(302, `https://${cfg.teamDomain}/cdn-cgi/access/login/${host}`);
    return;
  }
  if (navigate && why) {
    const as = why.email ? ` as <b>${htmlEscape(why.email)}</b>` : "";
    const detail = REJECT_PAGE_REASONS[why.reason] ?? why.reason;
    res
      .status(403)
      .type("html")
      .send(
        `<!doctype html><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">` +
          `<title>Jarvis: sign-in refused</title><body style="font:16px system-ui;max-width:560px;margin:15vh auto;padding:0 20px">` +
          `<h1 style="font-size:20px">Signed in${as}, but Jarvis refused it</h1>` +
          `<p>Cloudflare Access let you in, but Jarvis rejected the token: ${htmlEscape(detail)}.</p>` +
          `<p><a href="https://${htmlEscape(cfg.teamDomain)}/cdn-cgi/access/logout">Sign out of Access</a> and try another account.</p>`,
      );
    return;
  }
  res.status(401).json({ error: "authentication required" });
}

function requireAccessJwt(req: Request, res: Response, next: NextFunction, cfg: AccessConfig): void {
  const token = (req.header("cf-access-jwt-assertion") || "").trim();
  const kid = token ? jwtKid(token) : null;
  if (!kid) {
    // No token at all (a bot, or a request that never went through Access):
    // the normal login redirect, not logged. A token without a kid is logged.
    rejectAccess(req, res, cfg, token ? { reason: "malformed" } : undefined);
    return;
  }
  jwksFor(cfg.teamDomain)
    .keysFor(kid)
    .then((keys) => {
      const result = verifyAccessJwt(token, { ...cfg, now: Date.now(), keys });
      if (result.ok) next();
      else rejectAccess(req, res, cfg, { reason: result.reason, email: result.email });
    })
    .catch((err) => {
      if (err instanceof JwksUnavailableError) {
        console.warn(`[security] ${err.message}`);
        res.status(503).json({ error: "access keys unavailable" });
        return;
      }
      next(err);
    });
}

/** Auth middleware applied to BOTH routers. Accepts a Bearer/x-api-key header
 *  (machine clients) OR a valid signed session cookie (browser), or in Access
 *  mode a valid Access JWT instead of the cookie. Fail-closed: remote and
 *  machine requests always need credentials; local browsers do not. */
export function requireAuth(req: Request, res: Response, next: NextFunction): void {
  if (isLocalBrowser(req)) {
    next();
    return;
  }
  const key = resolveApiKey();

  const token = bearerToken(req);
  if (token && constantTimeEqual(token, key)) {
    next();
    return;
  }

  const access = accessConfigFromEnv(process.env);
  if (access) {
    requireAccessJwt(req, res, next, access);
    return;
  }

  const cookies = parseCookies(req.header("cookie"));
  const session = cookies[SESSION_COOKIE];
  if (session && verifySession(session)) {
    next();
    return;
  }

  // Browsers navigating the UI get a login redirect; API clients get JSON 401.
  const wantsHtml = (req.header("accept") || "").includes("text/html");
  if (wantsHtml && req.method === "GET") {
    res.redirect("/login");
    return;
  }
  res.status(401).json({ error: "authentication required" });
}

/** GET /login — minimal form. POST /login — exchange key for a session cookie. */
export function loginPageHandler(req: Request, res: Response): void {
  if (isLocalBrowser(req)) {
    res.redirect("/");
    return;
  }
  if (accessConfigFromEnv(process.env)) {
    res.status(404).json({ error: "cookie login is off in Access mode" });
    return;
  }
  res
    .status(200)
    .type("html")
    .send(
      "<!doctype html><meta charset=utf-8>" +
        "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'self'\">" +
        "<title>Jarvis login</title>" +
        "<form method=post action=/login>" +
        "<p>Dashboard API key:</p>" +
        "<input name=key type=password autofocus style='width:24rem'>" +
        "<button type=submit>Log in</button>" +
        "</form>"
    );
}

export function loginSubmitHandler(req: Request, res: Response): void {
  if (accessConfigFromEnv(process.env)) {
    res.status(404).json({ error: "cookie login is off in Access mode" });
    return;
  }
  const provided = String((req.body && req.body.key) || "").trim();
  const key = resolveApiKey();
  if (!provided || !constantTimeEqual(provided, key)) {
    res.status(401).type("html").send("Invalid key. <a href=/login>Try again</a>.");
    return;
  }
  const expiry = Date.now() + SESSION_TTL_MS;
  const cookie = signSession(expiry);
  const secure = (process.env.AUGMENTAGENT_COOKIE_SECURE || "").toLowerCase() === "true";
  res.setHeader(
    "Set-Cookie",
    `${SESSION_COOKIE}=${encodeURIComponent(cookie)}; HttpOnly; SameSite=Strict; Path=/; Max-Age=${Math.floor(
      SESSION_TTL_MS / 1000
    )}${secure ? "; Secure" : ""}`
  );
  res.redirect("/");
}

// --- Host + Origin guard (anti DNS-rebinding / anti CSRF) -----------------
//
// allow-list of host:port values that may reach the dashboard. Defaults cover
// the loopback names a same-origin browser uses; AUGMENTAGENT_ALLOWED_HOSTS adds
// the public hostname for split-mode reverse-proxy deployments.
function allowedHosts(): Set<string> {
  const port = getDashboardPort();
  const base = [
    `localhost:${port}`,
    `127.0.0.1:${port}`,
    `[::1]:${port}`,
    "localhost",
    "127.0.0.1",
  ];
  const extra = (process.env.AUGMENTAGENT_ALLOWED_HOSTS || "")
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean);
  return new Set([...base, ...extra].map((h) => h.toLowerCase()));
}

function hostOf(value: string): string {
  try {
    return new URL(value).host.toLowerCase();
  } catch {
    return "";
  }
}

/** Validates the Host header against the allow-list on every request (stops
 *  DNS-rebinding, where an attacker-controlled name resolves to 127.0.0.1), and
 *  the Origin/Referer on state-changing methods (stops cross-origin CSRF POSTs
 *  from any page the operator visits). */
export function hostOriginGuard(req: Request, res: Response, next: NextFunction): void {
  const allow = allowedHosts();

  const host = (req.headers.host || "").toLowerCase();
  if (!host || !allow.has(host)) {
    res.status(403).json({ error: "host not allowed" });
    return;
  }

  const stateChanging =
    req.method === "POST" || req.method === "PUT" || req.method === "DELETE" || req.method === "PATCH";
  if (stateChanging) {
    const origin = req.header("origin");
    const referer = req.header("referer");
    if (origin) {
      if (!allow.has(hostOf(origin))) {
        res.status(403).json({ error: "cross-origin request rejected" });
        return;
      }
    } else if (referer) {
      if (!allow.has(hostOf(referer))) {
        res.status(403).json({ error: "cross-origin request rejected" });
        return;
      }
    }
    // No Origin and no Referer: allowed only for same-origin non-browser
    // clients that already passed Bearer auth (curl/CLI). Browsers always send
    // at least one on cross-origin requests, so this does not weaken the CSRF
    // guard for the form-post / fetch vectors the issue describes.
  }
  next();
}

// --- Content-Security-Policy ---------------------------------------------
//
// Strict policy. htmx and its SSE extension are vendored into public/vendor/
// (see public/vendor/VERSIONS.md), so scripts load from 'self' only.
// 'unsafe-inline' is permitted for style only because the views use inline
// style attributes.
export function contentSecurityPolicy(_req: Request, res: Response, next: NextFunction): void {
  res.setHeader(
    "Content-Security-Policy",
    [
      "default-src 'self'",
      "script-src 'self'",
      "style-src 'self' 'unsafe-inline'",
      "img-src 'self' data: blob:",
      "connect-src 'self'",
      "font-src 'self' data:",
      "frame-ancestors 'none'",
      "base-uri 'self'",
      "form-action 'self'",
      "object-src 'none'",
    ].join("; ")
  );
  res.setHeader("X-Content-Type-Options", "nosniff");
  res.setHeader("X-Frame-Options", "DENY");
  res.setHeader("Referrer-Policy", "same-origin");
  next();
}

// --- Reddit OAuth state (anti OAuth-CSRF / code-fixation) -----------------
//
// Per-flow random state, persisted (single-operator, single in-flight flow is
// the realistic case) and validated on callback.
const CONFIG_REDDIT_STATE = "reddit_oauth_state";

export function newRedditState(): string {
  const state = randomBytes(24).toString("hex");
  setConfig(CONFIG_REDDIT_STATE, state);
  return state;
}

export function consumeRedditState(provided: string): boolean {
  const stored = (getConfig(CONFIG_REDDIT_STATE) || "").trim();
  if (!stored || !provided) return false;
  const ok = constantTimeEqual(provided, stored);
  // One-time use: clear regardless so a captured state can't be replayed.
  setConfig(CONFIG_REDDIT_STATE, "");
  return ok;
}
