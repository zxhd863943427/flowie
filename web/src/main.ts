import { loadBootFonts, loadDeferredFonts } from "./fonts";
import { applyWebUpdate, registerServiceWorker } from "./pwa";

interface ImageEntry {
  name: string;
  bytes: Uint8Array;
}

interface StorageBridge {
  hasOpfs(): boolean;
  takeDb(): Uint8Array | null;
  takeImages(): ImageEntry[];
  saveDb(bytes: Uint8Array): void;
  saveSnapshot(name: string, bytes: Uint8Array): void;
  saveImage(name: string, bytes: Uint8Array): void;
  clearImages(): void;
  flush(): Promise<void>;
}

declare global {
  var __flowieStorage: StorageBridge;
  var __flowieFlush: (() => Promise<void>) | undefined;
  var __flowieApplyWebUpdate: (() => Promise<void>) | undefined;
  var __flowieInspect: (() => string) | undefined;
}

function startStorageWorker(): Promise<StorageBridge> {
  return new Promise((resolve) => {
    const worker = new Worker(new URL("./storage-worker.ts", import.meta.url), { type: "module" });
    let flushId = 1;
    const pendingFlushes = new Map<number, () => void>();
    let readyResolved = false;

    const fallback = (): StorageBridge => ({
      hasOpfs: () => false,
      takeDb: () => null,
      takeImages: () => [],
      saveDb: () => {},
      saveSnapshot: () => {},
      saveImage: () => {},
      clearImages: () => {},
      flush: async () => {},
    });

    worker.onerror = () => {
      if (!readyResolved) {
        readyResolved = true;
        resolve(fallback());
      }
    };

    worker.onmessage = (event: MessageEvent) => {
      const msg = event.data;
      if (msg.type === "ready" && !readyResolved) {
        readyResolved = true;
        const hasOpfs = Boolean(msg.hasOpfs);
        let initialDb: Uint8Array | null = msg.db ?? null;
        let initialImages: ImageEntry[] = msg.images ?? [];

        resolve({
          hasOpfs: () => hasOpfs,
          takeDb: () => {
            const db = initialDb;
            initialDb = null;
            return db;
          },
          takeImages: () => {
            const imgs = initialImages;
            initialImages = [];
            return imgs;
          },
          saveDb: (bytes: Uint8Array) => {
            if (!hasOpfs) return;
            const copy = new Uint8Array(bytes);
            worker.postMessage({ type: "saveDb", bytes: copy }, [copy.buffer]);
          },
          saveSnapshot: (name: string, bytes: Uint8Array) => {
            if (!hasOpfs) return;
            const copy = new Uint8Array(bytes);
            worker.postMessage({ type: "saveSnapshot", name, bytes: copy }, [copy.buffer]);
          },
          saveImage: (name: string, bytes: Uint8Array) => {
            if (!hasOpfs) return;
            const copy = new Uint8Array(bytes);
            worker.postMessage({ type: "saveImage", name, bytes: copy }, [copy.buffer]);
          },
          clearImages: () => {
            if (!hasOpfs) return;
            worker.postMessage({ type: "clearImages" });
          },
          flush: () => {
            if (!hasOpfs) return Promise.resolve();
            const id = flushId++;
            return new Promise<void>((done) => {
              pendingFlushes.set(id, done);
              worker.postMessage({ type: "flush", id });
            });
          },
        });
      } else if (msg.type === "flushed") {
        const done = pendingFlushes.get(msg.id);
        if (done) {
          pendingFlushes.delete(msg.id);
          done();
        }
      }
    };

    worker.postMessage({ type: "init" });
  });
}

function createMemoryStorageBridge(): StorageBridge {
  return {
    hasOpfs: () => false,
    takeDb: () => null,
    takeImages: () => [],
    saveDb: () => {},
    saveSnapshot: () => {},
    saveImage: () => {},
    clearImages: () => {},
    flush: async () => {},
  };
}

function installSandboxLocalStorage(lang: string | null): void {
  const mem = new Map<string, string>();
  if (lang === "zh-CN" || lang === "en") {
    mem.set("flowie.config", JSON.stringify({ language: lang }));
  }
  const fakeStorage: Storage = {
    get length() {
      return mem.size;
    },
    clear() {
      mem.clear();
    },
    getItem(key: string) {
      return mem.has(key) ? mem.get(key)! : null;
    },
    key(index: number) {
      return Array.from(mem.keys())[index] ?? null;
    },
    removeItem(key: string) {
      mem.delete(key);
    },
    setItem(key: string, value: string) {
      mem.set(key, String(value));
    },
  };
  try {
    Object.defineProperty(window, "localStorage", {
      value: fakeStorage,
      configurable: true,
    });
  } catch {
    // Ignore if browser forbids redefining window.localStorage.
  }
}

async function boot(): Promise<void> {
  const params = new URLSearchParams(window.location.search);
  const isSandbox = params.get("sandbox") === "1";
  if (isSandbox) {
    installSandboxLocalStorage(params.get("lang"));
  } else {
    registerServiceWorker();
  }
  const [storage, wasm, bootFonts] = await Promise.all([
    isSandbox ? Promise.resolve(createMemoryStorageBridge()) : startStorageWorker(),
    import("../pkg/flowie_app.js").then(async (m) => {
      await m.default();
      return m;
    }),
    loadBootFonts(),
  ]);
  globalThis.__flowieStorage = storage;
  globalThis.__flowieFlush = () => {
    // Saves wait for commits to pause; post the latest copy before waiting for the worker.
    wasm.flush_flowie_db?.();
    return storage.flush();
  };
  globalThis.__flowieApplyWebUpdate = applyWebUpdate;

  wasm.start_flowie(bootFonts, loadDeferredFonts());
}

boot().catch((err) => {
  console.error("Flowie failed to start:", err);
  const pre = document.createElement("pre");
  pre.style.cssText = "margin:24px;font:14px/1.5 monospace;color:#c00;white-space:pre-wrap;";
  pre.textContent = `Flowie failed to start: ${err instanceof Error ? err.message : String(err)}`;
  document.body.appendChild(pre);
});
