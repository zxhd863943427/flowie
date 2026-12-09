// Dedicated Worker owning OPFS persistence (`flowie/flowie.sqlite`, `images/*`, `snapshots/*`)
// via `FileSystemSyncAccessHandle` so main-thread GPUI + SQLite `memvfs` saves persist across reloads.

interface SyncAccessHandle {
  getSize(): number;
  read(buffer: ArrayBufferView, options?: { at?: number }): number;
  write(buffer: ArrayBufferView, options?: { at?: number }): number;
  truncate(newSize: number): void;
  flush(): void;
  close(): void;
}

interface OpfsFileHandle extends FileSystemFileHandle {
  createSyncAccessHandle?(): Promise<SyncAccessHandle>;
}

interface ImageEntry {
  name: string;
  bytes: Uint8Array;
}

type WorkerRequest =
  | { type: "init" }
  | { type: "saveDb"; bytes: Uint8Array }
  | { type: "saveSnapshot"; name: string; bytes: Uint8Array }
  | { type: "saveImage"; name: string; bytes: Uint8Array }
  | { type: "clearImages" }
  | { type: "flush"; id: number };

let appDir: FileSystemDirectoryHandle | null = null;
let imagesDir: FileSystemDirectoryHandle | null = null;
let snapshotsDir: FileSystemDirectoryHandle | null = null;
let dbAccess: SyncAccessHandle | null = null;

async function writeFileBytes(dir: FileSystemDirectoryHandle, name: string, bytes: Uint8Array): Promise<void> {
  const handle = (await dir.getFileHandle(name, { create: true })) as OpfsFileHandle;
  if (handle.createSyncAccessHandle) {
    const sync = await handle.createSyncAccessHandle();
    try {
      sync.truncate(0);
      sync.write(bytes, { at: 0 });
      sync.flush();
    } finally {
      sync.close();
    }
    return;
  }
  const writable = await handle.createWritable();
  await writable.write(bytes.slice().buffer);
  await writable.close();
}

async function initOpfs(): Promise<void> {
  try {
    if (!navigator.storage?.getDirectory) {
      self.postMessage({ type: "ready", hasOpfs: false, db: null, images: [] });
      return;
    }
    const root = await navigator.storage.getDirectory();
    appDir = await root.getDirectoryHandle("flowie", { create: true });
    imagesDir = await appDir.getDirectoryHandle("images", { create: true });
    snapshotsDir = await appDir.getDirectoryHandle("snapshots", { create: true });

    const dbHandle = (await appDir.getFileHandle("flowie.sqlite", { create: true })) as OpfsFileHandle;
    if (!dbHandle.createSyncAccessHandle) {
      self.postMessage({ type: "ready", hasOpfs: false, db: null, images: [] });
      return;
    }
    dbAccess = await dbHandle.createSyncAccessHandle();
    const size = dbAccess.getSize();
    let db: Uint8Array | null = null;
    if (size > 0) {
      db = new Uint8Array(size);
      dbAccess.read(db, { at: 0 });
    }

    const images: ImageEntry[] = [];
    const dirEntries = (imagesDir as unknown as { entries(): AsyncIterableIterator<[string, FileSystemHandle]> }).entries();
    for await (const [name, handle] of dirEntries) {
      if (handle.kind !== "file") continue;
      const file = await (handle as FileSystemFileHandle).getFile();
      const buf = await file.arrayBuffer();
      images.push({ name, bytes: new Uint8Array(buf) });
    }

    const transfers: Transferable[] = [];
    if (db) transfers.push(db.buffer);
    for (const img of images) transfers.push(img.bytes.buffer);
    self.postMessage({ type: "ready", hasOpfs: true, db, images }, { transfer: transfers });
  } catch {
    dbAccess = null;
    appDir = null;
    imagesDir = null;
    snapshotsDir = null;
    self.postMessage({ type: "ready", hasOpfs: false, db: null, images: [] });
  }
}

let queue: Promise<void> = Promise.resolve();
// The newest database copy not written yet: copies that arrive while one is being written
// replace each other, so a burst of saves writes once and memory doesn't grow with it.
let pendingDb: Uint8Array | null = null;

self.onmessage = (event: MessageEvent<WorkerRequest>) => {
  const msg = event.data;
  if (msg.type === "saveDb") {
    pendingDb = msg.bytes;
  }
  queue = queue.then(async () => {
    switch (msg.type) {
      case "init":
        await initOpfs();
        break;
      case "saveDb": {
        const bytes = pendingDb;
        pendingDb = null;
        if (dbAccess && bytes) {
          // Write over the old copy before cutting it to length, so a tab closed mid-write
          // never leaves an empty file.
          dbAccess.write(bytes, { at: 0 });
          dbAccess.truncate(bytes.byteLength);
          dbAccess.flush();
        }
        break;
      }
      case "saveSnapshot":
        if (snapshotsDir) {
          await writeFileBytes(snapshotsDir, msg.name, msg.bytes);
        }
        break;
      case "saveImage":
        if (imagesDir) {
          await writeFileBytes(imagesDir, msg.name, msg.bytes);
        }
        break;
      case "clearImages":
        if (appDir) {
          await appDir.removeEntry("images", { recursive: true }).catch(() => {});
          imagesDir = await appDir.getDirectoryHandle("images", { create: true });
        }
        break;
      case "flush":
        dbAccess?.flush();
        self.postMessage({ type: "flushed", id: msg.id });
        break;
    }
  });
};
