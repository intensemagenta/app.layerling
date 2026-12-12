// layerling desktop file bridge.
//
// The web app writes into files of the user's choosing where the browser offers the File System Access
// pickers, and hands everything else to the browser as a download. This webview has neither, so this script,
// run before the page's own code, provides:
//   - window.showSaveFilePicker / window.showOpenFilePicker on top of the native macOS panels, with handles
//     that read and write through the shell (save, Ctrl+S into the same file, open, STL/3MF export, backups);
//   - a native save panel for every download link the page clicks (STEP, OBJ, SVG, DXF, PNG, PDF, ...).
(() => {
  if (window.__layerlingFileBridge) return;
  window.__layerlingFileBridge = true;

  const invoke = (cmd, args, options) => {
    const core = window.__TAURI__ && window.__TAURI__.core;
    if (core) return core.invoke(cmd, args, options);
    return window.__TAURI_INTERNALS__.invoke(cmd, args, options);
  };

  const abortError = () => new DOMException("The user aborted a request.", "AbortError");

  const baseName = (path) => path.split("/").pop() || path;

  const MEDIA_TYPES = {
    lyl: "application/vnd.layerling.project+zip", skf: "application/octet-stream", stl: "model/stl", "3mf": "model/3mf",
    obj: "model/obj", step: "model/step", stp: "model/step", svg: "image/svg+xml", png: "image/png",
    jpg: "image/jpeg", jpeg: "image/jpeg", dxf: "image/vnd.dxf", pdf: "application/pdf", zip: "application/zip",
    json: "application/json",
  };
  const mediaTypeOf = (name) => MEDIA_TYPES[(name.split(".").pop() || "").toLowerCase()] || "";

  /** The pickers' `types` option as the panel's filters: [{ name, extensions without the dot }]. */
  const filtersOf = (types) =>
    (Array.isArray(types) ? types : [])
      .map((type) => ({
        name: type.description || "Files",
        extensions: Object.values(type.accept || {})
          .flat()
          .map((ext) => String(ext).replace(/^\./, ""))
          .filter(Boolean),
      }))
      .filter((filter) => filter.extensions.length > 0);

  async function toBytes(data) {
    if (data == null) return new Uint8Array(0);
    if (data instanceof Uint8Array) return data;
    if (data instanceof ArrayBuffer) return new Uint8Array(data);
    if (ArrayBuffer.isView(data)) return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    if (data instanceof Blob) return new Uint8Array(await data.arrayBuffer());
    if (typeof data === "string") return new TextEncoder().encode(data);
    if (typeof data === "object" && "data" in data) return toBytes(data.data); // { type: "write", data }
    throw new TypeError("Cannot write this kind of data");
  }

  const writeBytes = (path, bytes) =>
    invoke("write_file", bytes, { headers: { "x-path": encodeURIComponent(path) } });

  class DesktopFileHandle {
    constructor(path) {
      this.kind = "file";
      this.path = path;
      this.name = baseName(path);
    }
    async getFile() {
      const [buffer, stat] = await Promise.all([invoke("read_file", { path: this.path }), invoke("stat_file", { path: this.path })]);
      return new File([buffer], this.name, { type: mediaTypeOf(this.name), lastModified: stat.modified });
    }
    async createWritable() {
      let chunks = [];
      let done = false;
      return {
        write: async (data) => {
          if (done) throw new TypeError("The file is closed");
          chunks.push(await toBytes(data));
        },
        close: async () => {
          if (done) return;
          done = true;
          const bytes = new Uint8Array(await new Blob(chunks).arrayBuffer());
          chunks = [];
          await writeBytes(this.path, bytes);
        },
        abort: async () => {
          done = true;
          chunks = [];
        },
      };
    }
    async queryPermission() {
      return "granted";
    }
    async requestPermission() {
      return "granted";
    }
    async remove() {
      await invoke("remove_file", { path: this.path });
    }
    async isSameEntry(other) {
      return !!other && other.path === this.path;
    }
  }

  window.showSaveFilePicker = async (options = {}) => {
    const path = await invoke("pick_save", {
      suggestedName: options.suggestedName || null,
      filters: filtersOf(options.types),
      id: options.id || null,
    });
    if (!path) throw abortError();
    return new DesktopFileHandle(path);
  };

  window.showOpenFilePicker = async (options = {}) => {
    const paths = await invoke("pick_open", {
      multiple: !!options.multiple,
      filters: filtersOf(options.types),
      id: options.id || null,
    });
    if (!paths || paths.length === 0) throw abortError();
    return paths.map((path) => new DesktopFileHandle(path));
  };

  // Files double-clicked in Finder: the page takes them from window.launchQueue, as the installed web app
  // does. The shell keeps them until the page has set its consumer, so a file that started the app is not
  // lost while the page is still loading.
  let launchConsumer = null;
  async function takeLaunchedFiles() {
    if (!launchConsumer) return;
    const paths = await invoke("take_launched_files");
    if (paths && paths.length > 0) launchConsumer({ files: paths.map((path) => new DesktopFileHandle(path)) });
  }
  window.__layerlingFilesLaunched = () => {
    takeLaunchedFiles().catch((error) => console.error("layerling: opening the file failed", error));
  };
  if (!window.launchQueue) {
    window.launchQueue = {
      setConsumer(consumer) {
        launchConsumer = consumer;
        window.__layerlingFilesLaunched();
      },
    };
  }

  // Downloads: a link with `download` pointing at a blob: or data: URL opens a save panel instead. The page
  // revokes its blob URL a moment after the click, so the bytes are fetched at once, before the panel opens.
  async function saveDownload(href, fileName) {
    const blob = fetch(href).then((response) => response.blob());
    const extension = (fileName.includes(".") ? fileName.split(".").pop() : "").toLowerCase();
    const path = await invoke("pick_save", {
      suggestedName: fileName,
      filters: extension ? [{ name: `${extension.toUpperCase()} file`, extensions: [extension] }] : [],
      id: `download-${extension || "file"}`,
    });
    if (!path) return;
    await writeBytes(path, await toBytes(await blob));
  }

  const nativeClick = HTMLAnchorElement.prototype.click;
  HTMLAnchorElement.prototype.click = function click() {
    const fileName = this.getAttribute("download");
    const href = this.href || "";
    if (fileName !== null && /^(blob:|data:)/.test(href)) {
      saveDownload(href, fileName || "download").catch((error) => {
        console.error("layerling: saving the file failed", error);
        window.alert(`The file could not be saved.\n\n${error && error.message ? error.message : error}`);
      });
      return;
    }
    return nativeClick.call(this);
  };
})();
