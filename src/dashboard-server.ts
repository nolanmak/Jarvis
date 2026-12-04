import dotenv from "dotenv";
dotenv.config();

// #375 — prefix every console line with a UTC timestamp. The dashboard's
// stdout/stderr land in append-only files via systemd; without timestamps,
// failures (e.g. the stale-key OAuth 401s #375 chased) can't be dated
// against key rotations or restarts. Installed before any other import
// runs so early startup logging is covered too.
for (const level of ["log", "info", "warn", "error"] as const) {
  const orig = console[level].bind(console);
  console[level] = (...args: unknown[]) =>
    orig(`[${new Date().toISOString()}]`, ...args);
}

import express from "express";
import http from "http";
import { listen } from "./socketActivation";
import path from "path";
import { initDb, listPushSubscriptions, removePushSubscription } from "./db";
import webpush from "web-push";
import { startInboxPush } from "./web/inboxPush";
import { webReadDb } from "./web/routes";
import dashboardRouter from "./dashboard";
import apiV1Router from "./apiV1";
import webhooksRouter from "./webhooks";
import {
  getBindHost,
  getDashboardPort,
  resolveApiKey,
  hostOriginGuard,
  contentSecurityPolicy,
  loginPageHandler,
  assertAccessConfig,
  loginSubmitHandler,
} from "./security";

const DASHBOARD_PORT = getDashboardPort();
const DASHBOARD_HOST = getBindHost();

function main(): void {
  // #360: honor AUGMENTAGENT_DB so a tenant/test DB isn't silently ignored in
  // favor of the default ./data.db. `initDb` falls back to the default when
  // this is undefined.
  initDb(process.env.AUGMENTAGENT_DB);

  const app = express();

  // Ensure auth is initialized (generates+persists+logs a key on first run).
  resolveApiKey();
  // #2708: refuse to start on partial AUGMENTAGENT_CF_ACCESS_* config.
  assertAccessConfig();

  // #297: DNS-rebinding (Host allow-list) + CSRF (Origin/Referer) guard and
  // strict CSP/security headers, applied before any handler.
  app.use(hostOriginGuard);
  app.use(contentSecurityPolicy);

  // Provider webhooks need the raw body for HMAC verification — mount
  // BEFORE express.json() so the JSON parser doesn't consume the stream.
  app.use(webhooksRouter);

  app.use(express.json());
  app.use(express.urlencoded({ extended: true }));
  app.use(express.static(path.join(__dirname, "..", "public")));
  app.set("view engine", "ejs");
  app.set("views", path.join(__dirname, "..", "views"));

  // #297: unauthenticated login surface (issues the session cookie the UI uses).
  app.get("/login", loginPageHandler);
  app.post("/login", loginSubmitHandler);

  // Routes — versioned JSON API first (split-deployment surface from #1),
  // then the EJS-rendered dashboard UI. Without these mounts, /api/v1/*
  // and /webhooks/* both 404 in production: the dashboard-server entry
  // point had diverged from src/index.ts which mounts them.
  app.use(apiV1Router);
  app.use(dashboardRouter);

  // #3232: notices the daemon mirrors into the app's Inbox thread go out as
  // web push to every subscribed device. Off until VAPID keys are configured.
  const inboxPush = startInboxPush({
    env: process.env,
    webpush,
    readDb: webReadDb(),
    subscriptions: listPushSubscriptions,
    remove: removePushSubscription,
  });
  console.log(inboxPush ? "Inbox push notifications on" : "Inbox push notifications off (no VAPID keys)");

  // Adopt the port held by augmentagent-dashboard.socket when systemd passes
  // it (restarts then queue requests instead of refusing them); else bind.
  listen(http.createServer(app), DASHBOARD_PORT, DASHBOARD_HOST).then(
    ({ activated }) => {
      console.log(
        `Dashboard running at http://${DASHBOARD_HOST}:${DASHBOARD_PORT}` +
          (activated ? " (systemd socket)" : ""),
      );
    },
    (err) => {
      console.error(`Dashboard failed to listen: ${err.message}`);
      process.exit(1);
    },
  );
}

main();
