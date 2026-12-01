/** Self-hosted Tailwind build (replaces the deprecated Play CDN that the
 *  dashboard previously loaded at runtime). Output → public/tailwind.css,
 *  served by Express static at /tailwind.css. See views/partials/header.ejs.
 */
module.exports = {
  // web.js builds the live activity panel (j-live-*, j-step-*) in the browser.
  content: ["./views/**/*.ejs", "./public/web.js"],
  darkMode: "class",
  theme: {
    extend: {
      colors: {
        surface: { DEFAULT: "#1a1a2e", light: "#16213e", card: "#0f3460" },
        accent: { DEFAULT: "#e94560", soft: "#533483" },
        // Jarvis Dashboard tokens; values live in tailwind.input.css (dark + light).
        j: Object.fromEntries(
          ["bg", "panel", "elev", "line", "fg", "muted", "faint", "accent", "solid", "danger", "ok", "warn"].map(
            (k) => [k, `rgb(var(--j-${k}) / <alpha-value>)`],
          ),
        ),
      },
    },
  },
  plugins: [],
};
