# Vendored browser scripts

These files are served from `/vendor/` and loaded by `views/partials/header.ejs`.
They are copied unmodified from the published npm release tarballs and are not
listed in `package.json` (spec D9). `test/vendorHtmx.test.js` checks each file
against the hash below, and the header's `integrity` attributes must match.

| File | Package | Version | SRI |
| --- | --- | --- | --- |
| `htmx.min.js` | htmx.org | 2.0.4 | `sha384-HGfztofotfshcF7+8n44JQL2oJmowVChPTg48S+jvZoztPfvwD79OC/LTtG6dMp+` |
| `sse.min.js` | htmx-ext-sse | 2.2.4 | `sha384-A986SAtodyH8eg8x8irJnYUk7i9inVQqYigD6qZ9evobksGNIXfeFvDwLSHcp31N` |

Sources (tarball sha512 integrity verified against the npm registry):

- `https://registry.npmjs.org/htmx.org/-/htmx.org-2.0.4.tgz`, file `package/dist/htmx.min.js`
- `https://registry.npmjs.org/htmx-ext-sse/-/htmx-ext-sse-2.2.4.tgz`, file `package/dist/sse.min.js`

Both packages are licensed under the BSD Zero Clause License (0BSD).

## Updating

1. Download the new tarball from the registry and check its `dist.integrity`.
2. Copy the minified file here unmodified.
3. Recompute the hash: `openssl dgst -sha384 -binary <file> | base64`.
4. Update the table above and the `integrity` attribute in `views/partials/header.ejs`.

## TabAgent replay player

`tabagent-replay-player.js` plays a turn's browser recording in the dashboard
(#2845). It is TabAgent's standalone `replay-player.js`, a dependency-free
browser script, and is not listed in `package.json`. Unlike the htmx files it
is not on the npm registry yet, so it was built from source with TabAgent's
own build (`packages/bridge/build.mjs`) and a header comment naming the source
was prepended. `test/webReplay.test.js` checks the hash below, and the
`integrity` attribute in `views/web/app.ejs` must match.

- Package: `@nolmak/tabagent` 0.2.0, player `TabAgentReplay.version` 1.0.0, recording format 1
- Source: https://github.com/nolanmak/tabagent at commit `e1254e4929f48d10c8b6c225241fe430e935cefc`,
  file `packages/bridge/dist/replay-player/replay-player.js`
- License: MIT
- SRI: `sha384-CxMyPi3jF4SqNg8iWIleoN0Oq7Q0PxQbBygU3CDtAUBGdI/7Om/MBnfZa4/oIZf/`

To update: build TabAgent (`npm run build -w @nolmak/tabagent`), copy the file
here with the header comment updated, recompute the hash
(`openssl dgst -sha384 -binary <file> | base64`), and update this section and
`views/web/app.ejs`.

## Brain graph renderer (keepos)

`brain-graph/` holds the canvas brain renderer from keepos (#3096, epic #3100):
a plain-canvas force layout folded over a cortex, with no dependencies and no
build step. It is not on the npm registry and is not listed in `package.json`.
`test/webBrainRender.test.js` checks the hashes below.

- Source: https://github.com/edwardjones7/keepos at commit `4de70c1cf12a47e4d2ab1f076d5f47ffe053fb7e`,
  files `brain-graph/web/graph.js`, `brain-graph/web/graph.css` and `LICENSE`
- License: MIT (`brain-graph/LICENSE`)
- `graph.css` is unmodified. SRI: `sha384-s03tOo4zTpyEAblcUSPP/6bnTVqFrk1qZBwx3brAKvCYrU7myfP9oGTVp265v1Oq`
- `graph.js` is patched (below). SRI: `sha384-IybelFu7j6MEvrq3GumAvuqznu2NK7WsC3xtN90XxcEN634vdMJlCKvosxQQKML3`

The page script `public/js/brain.js` (the `window.Brain` API) and `public/brain.css`
(the CSS variables upstream's page defined inline) carry the rest of the adaptation.

Jarvis patches to `graph.js`, each marked `jarvis:` in the file:

1. A header comment naming the source.
2. `noteHref` asks `window.BRAIN.noteHref(id)` when the page supplies it, so notes
   link to dashboard routes instead of `obsidian://`.
3. `gSetData` takes an explicit group index (`note.group`) before falling back to
   prefix matching, keeps `ring` and `fade` per note, and keeps the edge style
   index (`edge[2]`).
4. `gDraw` strokes links in one batch per `window.BRAIN.edgeStyles` entry
   (`{width, alpha}`), so link, org and cosource edges look different.
5. `gDraw` multiplies a note's glow and core alpha by `fade` (unknown freshness)
   and strokes a `ring` around it (stale pages).

To update: download the three files at the new commit, re-apply the patches
(diff the vendored `graph.js` against upstream at the pinned commit to see them), run
`node --test test/webBrainRender.test.js`, recompute the hashes
(`openssl dgst -sha384 -binary <file> | base64`) and update this section.
