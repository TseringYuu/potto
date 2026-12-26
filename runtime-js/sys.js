// "potto:sys" standard ESM bridge — re-exports the host capability API.
const api = window.__pottoInternal?.sysApi || window.potto;
if (!api) {
  throw new Error("potto runtime bridge is not initialized");
}

export const env = api.env || "desktop";
export const app = api.app;
export const fs = api.fs;
export const db = api.db;
export const exec = api.exec;
export const pty = api.pty;
export const sidecar = api.sidecar;
export const dialog = api.dialog;
export const clipboard = api.clipboard;
export const net = api.net;
export const win = api.win;
export const menu = api.menu;
export const tray = api.tray;
export const shortcut = api.shortcut;
export const notify = api.notify;
export const drop = api.drop;
export const events = api.events;

export default api;
