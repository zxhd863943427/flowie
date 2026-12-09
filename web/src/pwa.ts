// Registers the Flowie offline service worker (`sw.js`).

const HOUR = 60 * 60 * 1000;

let registration: ServiceWorkerRegistration | undefined;
let checked = Date.now();

export function registerServiceWorker(): void {
  if (!import.meta.env.PROD || !("serviceWorker" in navigator)) return;
  const sw = navigator.serviceWorker;
  sw.register("sw.js")
    .then((reg) => {
      registration = reg;
    })
    .catch((error: unknown) => console.warn("Flowie: no offline page:", error));

  const check = () => {
    if (!registration || document.visibilityState !== "visible" || Date.now() - checked < HOUR) return;
    checked = Date.now();
    registration.update().catch(() => {
      // Offline: try again next time.
    });
  };
  document.addEventListener("visibilitychange", check);
  window.addEventListener("focus", check);
  setInterval(check, HOUR / 6);
}

export async function applyWebUpdate(): Promise<void> {
  try {
    await globalThis.__flowieFlush?.();
  } catch {
    // Best-effort OPFS flush before reload.
  }

  if ("serviceWorker" in navigator) {
    try {
      const reg = registration ?? (await navigator.serviceWorker.getRegistration());
      if (reg) {
        await reg.update().catch(() => {});
        const waiting = reg.waiting;
        if (waiting) {
          await new Promise<void>((resolve) => {
            let done = false;
            const finish = () => {
              if (!done) {
                done = true;
                resolve();
              }
            };
            navigator.serviceWorker.addEventListener("controllerchange", finish, { once: true });
            waiting.postMessage({ type: "skip-waiting" });
            setTimeout(finish, 1500);
          });
        }
      }
    } catch {
      // Proceed with reload even if SW registration isn't active.
    }
  }

  window.location.reload();
}
