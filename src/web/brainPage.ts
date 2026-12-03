// The Brain view (#3097, epic #3100): GET /brain renders the page; the browser
// loads the graph from /api/web/brain/graph (#3095) and follows wiki_touch /
// wiki_changed on /api/web/events. Mount behind requireAuth.

import { Router } from "express";
import { EDGE_STYLES, EXTRA_COLORS, SECTION_COLORS, STALE_RING, UNKNOWN_FADE } from "./brain.logic";
import { OWNER_ONLY_TAGS } from "./people.logic";

const MAX_FOCUS_CHARS = 300;

/** What public/js/brain-page.js needs to map the graph JSON as toBrainData() does. */
export function brainPageConfig() {
  return {
    sectionColors: SECTION_COLORS,
    extraColors: EXTRA_COLORS,
    edgeStyles: EDGE_STYLES,
    staleRing: STALE_RING,
    unknownFade: UNKNOWN_FADE,
    ownerOnlyTags: OWNER_ONLY_TAGS,
  };
}

export function createBrainRoutes(): Router {
  const router = Router();
  router.get("/brain", (req, res) => {
    const focus = typeof req.query.focus === "string" ? req.query.focus.slice(0, MAX_FOCUS_CHARS) : "";
    res.render("web/brain", { focus, config: JSON.stringify(brainPageConfig()), kbUrl: res.locals.kbUrl ?? "" });
  });
  return router;
}
