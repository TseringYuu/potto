// "potto:sys" standard ESM bridge — re-exports the host capability API.
const api = window.__pottoInternal?.sysApi || window.potto;
if (!api) {
  throw new Error("potto runtime bridge is not initialized");
}

export const env = api.env || "desktop";
export const fs = api.fs;
export const db = api.db;
export const exec = api.exec;
export const dialog = api.dialog;
export const clipboard = api.clipboard;
export const net = api.net;
export const win = api.win;
export const drop = api.drop;
export const events = api.events;

export default api;
