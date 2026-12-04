// Starts the Scalar API reference on /api/v1/docs. It is a file because the page's
// content security policy allows no inline script.
const theme = localStorage.getItem("theme");
const dark = theme === "dark" || (theme !== "light" && matchMedia("(prefers-color-scheme: dark)").matches);
// Every feature that talks to Scalar's own servers stays off.
const offline = { agent: { disabled: true } };

Scalar.createApiReference("#app", {
  sources: [
    { title: "Admin REST API", slug: "admin", url: "/api/v1/openapi.json", default: true, ...offline },
    { title: "SABnzbd API", slug: "sab", url: "/api/v1/docs/sab.json", ...offline },
  ],
  ...offline,
  telemetry: false,
  withDefaultFonts: false,
  hideClientButton: true,
  showDeveloperTools: "never",
  // A pasted API key must not stay in the browser's storage.
  persistAuth: false,
  // The theme follows the web UI's choice; it is changed there.
  forceDarkModeState: dark ? "dark" : "light",
  hideDarkModeToggle: true,
});
