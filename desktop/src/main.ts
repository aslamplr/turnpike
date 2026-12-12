import { mount } from "svelte";
import "./app.css";
import App from "./App.svelte";

// macOS gets an overlay title bar (see `tauri.conf.json`), so the header pads
// itself left for the traffic lights. The class is cosmetic and absent in jsdom
// and on Windows/Linux, where the window keeps its own frame.
if (/Macintosh|Mac OS X/.test(navigator.userAgent)) {
  document.documentElement.dataset.os = "macos";
}

const target = document.getElementById("app");
if (!target) throw new Error("#app is missing from index.html");

export default mount(App, { target });
