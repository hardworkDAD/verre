import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "./index.css";
import { initClient } from "./api/client";
import { takeLocalToken } from "./api/session";
import { loadDesktopRecovery } from "./state/store";
import { App } from "./App";
import { AppErrorBoundary, recordAppError } from "./components/AppErrorBoundary";
import { takePairingCode } from "./components/PairingPage";
import { ensureLocale } from "./i18n";
import { signalDesktopReady } from "./lib/desktopChrome";
import { applyLanguage, applyTheme, resolvedLanguage, usePrefs } from "./state/prefs";

window.addEventListener("error", (event) => {
  recordAppError("window.error", event.error ?? event.message);
});
window.addEventListener("unhandledrejection", (event) => {
  recordAppError("unhandledrejection", event.reason);
});

applyTheme();
applyLanguage();
const pairingCode = takePairingCode();
const localToken = takeLocalToken();
try {
  await Promise.all([
    initClient(),
    Promise.race([
      loadDesktopRecovery(),
      new Promise<void>((resolve) => setTimeout(resolve, 2000)),
    ]),
    Promise.race([
      ensureLocale(resolvedLanguage(usePrefs.getState().language)),
      new Promise<void>((resolve) => setTimeout(resolve, 500)),
    ]),
  ]);
} catch (error) {
  recordAppError("bootstrap", error);
  console.error("[Verre Bootstrap]", error);
}

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <AppErrorBoundary>
      <App pairingCode={pairingCode} localToken={localToken} />
    </AppErrorBoundary>
  </StrictMode>,
);
setTimeout(() => void signalDesktopReady(), 0);
