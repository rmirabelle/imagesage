import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { open, save } from "@tauri-apps/plugin-dialog";
import { ArrowClockwise, ArrowCounterClockwise, ArrowsOut, Camera, CheckCircle, ClipboardText, CornersOut, DownloadSimple, FilePlus, FilmStrip, FloppyDisk, FolderOpen, GearSix, ImageSquare, Info, Keyboard, MagnifyingGlass, Question, SpinnerGap, Stack, VideoCamera, Warning, WarningCircle, X } from "@phosphor-icons/react";
import { AboutDialog } from "./components/AboutDialog";
import { ShortcutsDialog } from "./components/ShortcutsDialog";
import { ConnectDialog, type SettingsSection } from "./components/ConnectDialog";
import { Editor, type EditorCommand, type LayerExport, type LayerVideoSource, type Notice } from "./components/Editor";
import { NewImageDialog } from "./components/NewImageDialog";
import { OpenDialog } from "./components/OpenDialog";
import { Tooltips } from "./components/Tooltips";
import type { SaveFormat } from "./components/SaveDialog";
import { MenuBar, type Menu } from "./components/MenuBar";
import { TitleBar } from "./components/TitleBar";
import { canvasFromDataUrl, canvasToDataUrl, createCanvas, scaledCanvas } from "./editor/canvas";
import { exceedsWholeImageLimits, fitWithinWholeImageLimits } from "./editor/region";
import { createManifest, parseManifest, type HistoryTile } from "./editor/document";
import { documentSpend, isDocumentDirty, type ImageDocument } from "./editor/imageDocument";
import type { DocumentOrigin } from "./editor/types";
import { clipFrames } from "./editor/clipSize";
import {
  CANCELLED_MESSAGE,
  DISCONNECTED,
  VIDEO_FROM_PICTURE,
  apiKeyStatus,
  cancelAiRequest,
  chooseLocalLoras,
  loadAiSettings,
  localModelReady,
  localStatus,
  makeLocalVideo,
  readyLocalModels,
  storeAiSettings,
  type AiSettings,
  type ApiKeyStatus,
  type KeyStatuses,
  type LocalConfig,
  type LocalLora,
  type LocalStatus,
  type Provider
} from "./lib/ai";
import { formatUsd, loadSpend, refreshPrices, spendTotals, usePrices } from "./lib/pricing";
import { listRecovery, removeRecovery, saveDocumentFile, saveRecovery } from "./lib/recovery";
import { checkForUpdate, getAppVersion, type UpdateInfo } from "./lib/updater";

type OpenedImageFile = {
  kind: "document" | "image";
  dataUrl: string;
  width: number;
  height: number;
  manifestJson: string | null;
  historyTiles: HistoryTile[];
};

type NewDocument = Pick<ImageDocument, "name" | "path" | "suggestedPath" | "sourcePath" | "createdAt" | "origin" | "surface" | "base" | "baseAdjust" | "history" | "historyIndex" | "startGeneration"> & {
  /** Generated images cost money, so they start unsaved; imported files start clean. */
  startsDirty: boolean;
  /** Keeps a recovered document's id, so its recovery file is reused. */
  id?: string;
};

const fileName = (path: string) => path.split(/[\\/]/).pop() || path;
/** Windows paths ignore case and accept both slashes, so two spellings of one file compare equal. */
const samePath = (a: string | null | undefined, b: string) => Boolean(a) && a!.replace(/\//g, "\\").toLowerCase() === b.replace(/\//g, "\\").toLowerCase();

/** An opened image too large for GPT Image, waiting for the user to choose whether to scale it down. */
type PendingImport = { path: string; surface: HTMLCanvasElement; target: { width: number; height: number } };
const documentNameFor = (path: string) => `${fileName(path).replace(/\.[^.]+$/, "") || "Untitled"}.imagesage`;
const SAVE_SEQUENCE_KEY = "imagesage.export-sequence";
/** The folder of the last export in this run of the app; it is in memory only, so the app forgets it on close. */
let lastExportFolder: string | null = null;
const folderOf = (path: string) => path.replace(/[\\/][^\\/]*$/, "");
/** A suggested export path: the file name in the last export folder, when there is one. */
const inLastExportFolder = (path: string) => lastExportFolder ? `${lastExportFolder}\\${fileName(path)}` : path;
/** Characters that Windows does not allow in file names become spaces. */
/** How many clips Export Layer Videos makes from each layer. */
const LAYER_VIDEO_COUNT = 3;
const safeFileName = (name: string) => name.replace(/[<>:"/\\|?*\u0000-\u001f]/g, " ").replace(/\s+/g, " ").trim().replace(/[. ]+$/, "");

type DocumentPanelProps = {
  document: ImageDocument;
  active: boolean;
  settings: AiSettings;
  openaiConnected: boolean;
  onRequestOpenAiSettings: () => void;
  readyLocalModels: string[];
  onRequestLocalSettings: () => void;
  localConfig: LocalConfig | null;
  loraBaseModels: Record<string, string>;
  onChooseLoras: (model: string, chosen: LocalLora[]) => void;
  onSettingsChange: (settings: AiSettings) => void;
  onCommit: (id: string, patch: Partial<Pick<ImageDocument, "base" | "baseAdjust" | "history" | "historyIndex">>, markDirty?: boolean) => void;
  onBusyChange: (id: string, busy: boolean) => void;
  /** Saves to the document's file; `saveAs` (or a document never saved) asks for a file first. */
  onSave: (id: string, saveAs?: boolean) => Promise<boolean>;
  onExport: (id: string, dataUrl: string, format: SaveFormat) => Promise<boolean>;
  onExportVideo: (id: string, video: Blob) => Promise<boolean>;
  onExportLayers: (id: string, layers: LayerExport[]) => Promise<boolean>;
  onExportLayerVideos: (id: string, size: string, prepare: () => Promise<LayerVideoSource[]>) => Promise<void>;
  videoExportRunning: boolean;
  onNotice: (notice: Notice) => void;
  onFileTask: <T>(label: string, work: () => Promise<T>) => Promise<T>;
  command: EditorCommand | null;
};

/** One object for "no LoRA base models yet", so the document panels stay memoized. */
const NO_BASE_MODELS: Record<string, string> = {};

const DocumentPanel = memo(function DocumentPanel(props: DocumentPanelProps) {
  return (
    <section
      id={`image-panel-${props.document.id}`}
      className={`image-document ${props.active ? "active" : ""}`}
      role="tabpanel"
      aria-labelledby={`image-tab-${props.document.id}`}
      aria-hidden={!props.active}
    >
      <Editor {...props} />
    </section>
  );
});

/** How long a message takes to slide in or out, in milliseconds (matches `.notice.corner` in the CSS). */
const NOTICE_SLIDE_MS = 420;

export default function App() {
  const [documents, setDocuments] = useState<ImageDocument[]>([]);
  const documentsRef = useRef(documents);
  documentsRef.current = documents;
  const [activeDocumentId, setActiveDocumentId] = useState<string | null>(null);
  const [settings, setSettingsState] = useState<AiSettings>(loadAiSettings);
  const [keyStatuses, setKeyStatuses] = useState<KeyStatuses>({ openai: DISCONNECTED });
  const openaiReady = keyStatuses.openai.connected;
  /** The optional local engine; null until its status loads. */
  const [localState, setLocalState] = useState<LocalStatus | null>(null);
  /** The local models whose files are set; one array per status, so the document panels stay memoized. */
  const localModels = useMemo(() => readyLocalModels(localState), [localState]);
  const localStateRef = useRef(localState);
  localStateRef.current = localState;
  /** Saves which LoRAs of a local model the next images use. The saved settings hold the choice, so image requests from other programs use it too. */
  const chooseLoras = useCallback((model: string, chosen: LocalLora[]) => {
    const status = localStateRef.current;
    const files = status?.config.models[model];
    if (!status || !files) return;
    const config = { ...status.config, models: { ...status.config.models, [model]: { ...files, chosenLoras: chosen } } };
    setLocalState({ ...status, config });
    chooseLocalLoras(model, chosen).catch(() => {});
  }, []);
  /** Re-renders when prices or the spend record change. */
  usePrices();
  const spend = spendTotals();
  const setKeyStatus = useCallback((provider: Provider, status: ApiKeyStatus) => {
    setKeyStatuses((current) => ({ ...current, [provider]: status }));
  }, []);
  const [storedNotice, setNotice] = useState<Notice>(null);
  /** A message about one image shows only while that image is selected; it waits, without closing, while another is. */
  const notice = storedNotice && (!storedNotice.documentId || storedNotice.documentId === activeDocumentId) ? storedNotice : null;
  /**
   * The message on screen. When `notice` ends, the last message stays a
   * moment with `noticeLeaving`, so it can slide out.
   */
  const [shownNotice, setShownNotice] = useState<Notice>(null);
  const [noticeLeaving, setNoticeLeaving] = useState(false);
  useLayoutEffect(() => {
    if (notice) {
      setShownNotice(notice);
      setNoticeLeaving(false);
      return;
    }
    setNoticeLeaving(true);
    const timer = window.setTimeout(() => {
      setShownNotice(null);
      setNoticeLeaving(false);
    }, NOTICE_SLIDE_MS);
    return () => window.clearTimeout(timer);
  }, [notice]);
  /** A message about an image that was closed is dropped. */
  useEffect(() => {
    if (storedNotice?.documentId && !documents.some((document) => document.id === storedNotice.documentId)) setNotice(null);
  }, [documents, storedNotice]);
  /** Where a message sits with an image open: the top-right corner of the work area around the image. Null centers it in the window. */
  const [noticePlace, setNoticePlace] = useState<{ top: number; left: number; width: number; height: number } | null>(null);
  useLayoutEffect(() => {
    if (!notice) return;
    const observer = new ResizeObserver(() => place());
    let observed: HTMLElement[] = [];
    let frame = 0;
    let tries = 0;
    function place() {
      const panel = activeDocumentId ? window.document.querySelector<HTMLElement>(`#image-panel-${CSS.escape(activeDocumentId)}`) : null;
      const areaElement = panel?.querySelector<HTMLElement>(".editor-workspace");
      const area = areaElement?.getBoundingClientRect();
      if (!areaElement || !area || area.width === 0 || area.height === 0) {
        setNoticePlace(null);
        /**
         * A newly opened image is not laid out yet when its notice appears.
         * Try again on the next frames until its panel has a size.
         */
        if (activeDocumentId && tries++ < 60) frame = requestAnimationFrame(place);
        return;
      }
      if (observed[0] !== areaElement) {
        observer.disconnect();
        observed = [areaElement];
        observer.observe(areaElement);
      }
      setNoticePlace({ top: area.top, left: area.left, width: area.width, height: area.height });
    }
    place();
    window.addEventListener("resize", place);
    return () => {
      cancelAnimationFrame(frame);
      observer.disconnect();
      window.removeEventListener("resize", place);
    };
  }, [notice, activeDocumentId]);
  const [aboutOpen, setAboutOpen] = useState(false);
  const [shortcutsOpen, setShortcutsOpen] = useState(false);
  const [openDialogOpen, setOpenDialogOpen] = useState(false);
  const [newImageOpen, setNewImageOpen] = useState(false);
  const [connectSection, setConnectSection] = useState<SettingsSection | null>(null);
  const [opening, setOpening] = useState(false);
  const [pendingCloseDocumentId, setPendingCloseDocumentId] = useState<string | null>(null);
  const [quitPending, setQuitPending] = useState(false);
  const [pendingImport, setPendingImport] = useState<PendingImport | null>(null);
  /** The revision of each document last written to the recovery folder. */
  const recoveryWrittenRef = useRef(new Map<string, number>());
  const recoveryCheckedRef = useRef(false);
  const [appVersion, setAppVersion] = useState("");
  const [startupUpdate, setStartupUpdate] = useState<UpdateInfo | null>(null);
  const pendingCloseDocument = documents.find((document) => document.id === pendingCloseDocumentId) ?? null;

  const showNotice = useCallback((next: Notice) => setNotice(next), []);
  /**
   * Each editor's messages belong to its image: they show only while it is
   * selected and close with it. One stable function per image, because the
   * editor's effects depend on it.
   */
  const documentNoticesRef = useRef(new Map<string, (next: Notice) => void>());
  const noticeFor = (documentId: string) => {
    let show = documentNoticesRef.current.get(documentId);
    if (!show) {
      show = (next: Notice) => setNotice(next && !next.documentId ? { ...next, documentId } : next);
      documentNoticesRef.current.set(documentId, show);
    }
    return show;
  };
  /** Labels of the file reads and writes now running; the loader shows the newest. */
  /** The Export Layer Videos run, for the bar below the tabs: which clip it makes now, and how far that clip is (0 to 1). */
  const [videoExport, setVideoExport] = useState<{ name: string; layer: number; layers: number; clip: number; made: number; total: number; progress: number } | null>(null);
  const videoExportRef = useRef<{ running: boolean; cancelled: boolean; requestId: string | null }>({ running: false, cancelled: false, requestId: null });
  const [fileTasks, setFileTasks] = useState<{ id: number; label: string }[]>([]);
  const fileTaskIdRef = useRef(0);
  const runFileTask = useCallback(async <T,>(label: string, work: () => Promise<T>): Promise<T> => {
    const id = ++fileTaskIdRef.current;
    setFileTasks((current) => [...current, { id, label }]);
    try {
      return await work();
    } finally {
      setFileTasks((current) => current.filter((task) => task.id !== id));
    }
  }, []);
  /** The pointer is over the notice; it does not close by itself meanwhile. */
  const [noticeHovered, setNoticeHovered] = useState(false);
  /** Success and warning messages close by themselves; errors stay until closed. */
  useEffect(() => {
    if (!notice || notice.tone === "error" || notice.sticky || noticeHovered) return;
    const delay = notice.tone === "warning" ? 8000 : notice.action ? 10000 : 3200;
    const timer = window.setTimeout(() => setNotice(null), delay);
    return () => window.clearTimeout(timer);
  }, [notice, noticeHovered]);
  useEffect(() => setNoticeHovered(false), [notice]);

  const setSettings = useCallback((next: AiSettings) => {
    setSettingsState(next);
    storeAiSettings(next);
  }, []);

  const mutateDocuments = useCallback((transform: (current: ImageDocument[]) => ImageDocument[]) => {
    setDocuments((current) => {
      const next = transform(current);
      documentsRef.current = next;
      return next;
    });
  }, []);

  const updateDocument = useCallback((id: string, patch: Partial<ImageDocument>) => {
    mutateDocuments((current) => current.map((document) => document.id === id ? { ...document, ...patch } : document));
  }, [mutateDocuments]);

  const addDocument = useCallback(({ startsDirty, id, ...initial }: NewDocument) => {
    const document: ImageDocument = {
      ...initial,
      id: id ?? crypto.randomUUID(),
      revision: 1,
      savedRevision: startsDirty ? 0 : 1,
      saving: false,
      busy: false
    };
    mutateDocuments((current) => [...current, document]);
    setActiveDocumentId(document.id);
  }, [mutateDocuments]);

  const removeDocument = useCallback((id: string) => {
    const current = documentsRef.current;
    const index = current.findIndex((document) => document.id === id);
    if (index < 0) return;
    const nextActiveId = current[index + 1]?.id ?? current[index - 1]?.id ?? null;
    mutateDocuments((items) => items.filter((document) => document.id !== id));
    setActiveDocumentId((activeId) => activeId === id ? nextActiveId : activeId);
    recoveryWrittenRef.current.delete(id);
    documentNoticesRef.current.delete(id);
    if (isTauri()) void removeRecovery(id).catch(() => {});
  }, [mutateDocuments]);

  /** True while a mouse button or pen is pressed anywhere, so recovery waits until painting or dragging ends. */
  const pointerPressedRef = useRef(false);
  useEffect(() => {
    const down = () => { pointerPressedRef.current = true; };
    const up = () => { pointerPressedRef.current = false; };
    window.addEventListener("pointerdown", down, true);
    window.addEventListener("pointerup", up, true);
    window.addEventListener("pointercancel", up, true);
    return () => {
      window.removeEventListener("pointerdown", down, true);
      window.removeEventListener("pointerup", up, true);
      window.removeEventListener("pointercancel", up, true);
    };
  }, []);

  /**
   * Automatic recovery: two seconds after the last change, when no pointer is
   * pressed and the app is idle, each image with unsaved work is copied to the
   * recovery folder; a saved image's copy is removed. A copy sends only new
   * layers and masks and is written on a worker thread (see `lib/recovery.ts`).
   */
  useEffect(() => {
    if (!isTauri()) return;
    let idle: number | null = null;
    let timer = 0;
    const writeCopies = () => {
      for (const document of documentsRef.current) {
        const written = recoveryWrittenRef.current.get(document.id);
        if (isDocumentDirty(document)) {
          if (written === document.revision) continue;
          recoveryWrittenRef.current.set(document.id, document.revision);
          saveRecovery(document).catch(() => recoveryWrittenRef.current.delete(document.id));
        } else if (written !== undefined) {
          recoveryWrittenRef.current.delete(document.id);
          void removeRecovery(document.id).catch(() => {});
        }
      }
    };
    const schedule = (delay: number) => {
      timer = window.setTimeout(() => {
        if (pointerPressedRef.current) {
          schedule(1500);
          return;
        }
        idle = window.requestIdleCallback(writeCopies, { timeout: 4000 });
      }, delay);
    };
    schedule(2000);
    return () => {
      window.clearTimeout(timer);
      if (idle !== null) window.cancelIdleCallback(idle);
    };
  }, [documents]);

  /** `markDirty` false keeps the document clean, for changes that are not edits (such as picking a layer). */
  const commitHistory = useCallback((id: string, patch: Partial<Pick<ImageDocument, "base" | "baseAdjust" | "history" | "historyIndex" | "surface">>, markDirty = true) => {
    mutateDocuments((current) => current.map((document) => document.id === id
      ? { ...document, ...patch, revision: document.revision + (markDirty ? 1 : 0) }
      : document));
  }, [mutateDocuments]);

  const setBusy = useCallback((id: string, busy: boolean) => updateDocument(id, { busy }), [updateDocument]);

  const restoreMainWindow = useCallback(async () => {
    if (!isTauri()) return;
    const appWindow = getCurrentWindow();
    try { await appWindow.unminimize(); } catch { /* The window may not be minimized. */ }
    try { await appWindow.setFocus(); } catch { /* Windows can deny foreground focus. */ }
  }, []);

  useEffect(() => {
    if (!isTauri()) return;
    let cancelled = false;
    apiKeyStatus("openai").then((status) => { if (!cancelled) setKeyStatus("openai", status); }).catch(() => {});
    localStatus().then((status) => { if (!cancelled) setLocalState(status); }).catch(() => {});
    void refreshPrices();
    void loadSpend();
    getAppVersion().then((version) => { if (!cancelled) setAppVersion(version); }).catch(() => {});
    checkForUpdate().then((info) => { if (!cancelled && info) setStartupUpdate(info); }).catch(() => {});
    return () => { cancelled = true; };
  }, [setKeyStatus]);

  const addImportedImage = useCallback((path: string, surface: HTMLCanvasElement) => {
    addDocument({
      name: documentNameFor(path),
      path: null,
      suggestedPath: path.replace(/[^\\/]*$/, documentNameFor(path)),
      sourcePath: path,
      createdAt: new Date().toISOString(),
      origin: { kind: "imported", fileName: fileName(path) },
      surface,
      history: [],
      historyIndex: 0,
      startsDirty: false
    });
  }, [addDocument]);

  const finishImport = useCallback((scale: boolean) => {
    if (!pendingImport) return;
    const { path, surface, target } = pendingImport;
    setPendingImport(null);
    addImportedImage(path, scale ? scaledCanvas(surface, target.width, target.height) : surface);
  }, [addImportedImage, pendingImport]);

  const openPath = useCallback(async (path: string) => {
    /** A file that is already open is selected, not opened a second time. */
    const alreadyOpen = documentsRef.current.find((document) => samePath(document.path, path) || samePath(document.sourcePath, path));
    if (alreadyOpen) {
      setActiveDocumentId(alreadyOpen.id);
      await restoreMainWindow();
      return;
    }
    setOpening(true);
    try {
      const { opened, surface } = await runFileTask(`Opening ${fileName(path)}…`, async () => {
        const opened = await invoke<OpenedImageFile>("open_image_file", { path, includeHistory: true });
        return { opened, surface: await canvasFromDataUrl(opened.dataUrl) };
      });
      if (opened.kind === "document") {
        if (!opened.manifestJson) throw new Error("The Image Sage document has no manifest.");
        const restored = parseManifest(opened.manifestJson, opened.historyTiles);
        addDocument({
          name: fileName(path),
          path,
          createdAt: restored.createdAt,
          origin: restored.origin,
          surface,
          base: restored.base,
          baseAdjust: restored.baseAdjust,
          history: restored.history,
          historyIndex: restored.historyIndex,
          startsDirty: false
        });
      } else if (exceedsWholeImageLimits(surface.width, surface.height)) {
        setPendingImport({ path, surface, target: fitWithinWholeImageLimits(surface.width, surface.height) });
      } else {
        addImportedImage(path, surface);
      }
    } catch (error) {
      showNotice({ tone: "error", message: String(error) });
    } finally {
      setOpening(false);
      await restoreMainWindow();
    }
  }, [addDocument, addImportedImage, restoreMainWindow, runFileTask, showNotice]);

  /** Reopens unsaved images left in the recovery folder by a crash or restart. */
  useEffect(() => {
    if (!isTauri() || recoveryCheckedRef.current) return;
    recoveryCheckedRef.current = true;
    void (async () => {
      const paths = await listRecovery().catch(() => [] as string[]);
      let recovered = 0;
      for (const recoveryPath of paths) {
        try {
          const opened = await invoke<OpenedImageFile>("open_image_file", { path: recoveryPath, includeHistory: true });
          if (!opened.manifestJson) continue;
          const restored = parseManifest(opened.manifestJson, opened.historyTiles);
          addDocument({
            id: fileName(recoveryPath).replace(/\.imagesage$/i, ""),
            name: restored.recovery?.name ?? "Recovered.imagesage",
            path: restored.recovery?.path ?? null,
            createdAt: restored.createdAt,
            origin: restored.origin,
            surface: await canvasFromDataUrl(opened.dataUrl),
            base: restored.base,
            baseAdjust: restored.baseAdjust,
            history: restored.history,
            historyIndex: restored.historyIndex,
            startsDirty: true
          });
          recovered++;
        } catch {
          /* An unreadable copy stays in the folder; it does not block the others. */
        }
      }
      if (recovered) {
        showNotice({
          tone: "success",
          message: `Recovered ${recovered === 1 ? "1 unsaved image" : `${recovered} unsaved images`} from the last session.`
        });
      }
    })();
  }, [addDocument, showNotice]);

  useEffect(() => {
    if (!isTauri()) return;
    let active = true;
    let stopListening: (() => void) | undefined;
    void (async () => {
      const stop = await listen<string>("open-document-requested", (event) => {
        void openPath(event.payload);
      });
      if (!active) {
        stop();
        return;
      }
      stopListening = stop;
      const pending = await invoke<string | null>("take_pending_open_document");
      if (active && pending) await openPath(pending);
    })();
    return () => {
      active = false;
      stopListening?.();
    };
  }, [openPath]);

  /**
   * The webview reloads the whole app on F5 and Ctrl+R, as a browser would,
   * which could lose unsaved work. Both are blocked here; the editor uses
   * Ctrl+R as Redo.
   */
  useEffect(() => {
    const blockReload = (event: KeyboardEvent) => {
      if (event.key === "F5" || (event.ctrlKey && event.key.toLowerCase() === "r")) event.preventDefault();
    };
    window.addEventListener("keydown", blockReload, true);
    return () => window.removeEventListener("keydown", blockReload, true);
  }, []);

  /** Closing the window quits Image Sage, so ask first when work is unsaved. */
  useEffect(() => {
    if (!isTauri()) return;
    let stop: (() => void) | undefined;
    void getCurrentWindow().onCloseRequested((event) => {
      if (documentsRef.current.some((document) => isDocumentDirty(document) || document.busy)) {
        event.preventDefault();
        setQuitPending(true);
      }
    }).then((unlisten) => { stop = unlisten; });
    return () => stop?.();
  }, []);

  /**
   * Opens a new tab with a blank canvas of the chosen size. The user starts
   * with a prompt, which generates the first layer, or adds a layer and paints.
   */
  const createBlank = useCallback((width: number, height: number) => {
    const origin: DocumentOrigin = { kind: "generated", prompt: "Blank image", model: "", quality: "", size: `${width}x${height}` };
    addDocument({
      name: "Untitled.imagesage",
      path: null,
      createdAt: new Date().toISOString(),
      origin,
      surface: createCanvas(width, height),
      history: [],
      historyIndex: 0,
      startsDirty: false
    });
    setNewImageOpen(false);
  }, [addDocument]);

  /**
   * Save writes over the document's own file. Save As, and the first save of a
   * new document, show the save dialog first: at the document's file, or for a
   * new document beside the image it came from. True when the file was saved.
   */
  const saveDocument = useCallback(async (documentId: string, saveAs = false): Promise<boolean> => {
    const document = documentsRef.current.find((candidate) => candidate.id === documentId);
    if (!document || !isTauri()) {
      showNotice({ tone: "error", message: "Saving documents is available in the Image Sage desktop app." });
      return false;
    }
    /** Saving works while AI edits run; a result that arrives later marks the document changed again. */
    if (document.saving) return false;
    updateDocument(documentId, { saving: true });
    try {
      const chosenPath = !saveAs && document.path ? document.path : await save({
        title: saveAs ? "Save Image Sage document as" : "Save Image Sage document",
        defaultPath: document.path ?? document.suggestedPath ?? document.name,
        filters: [{ name: "Image Sage document", extensions: ["imagesage"] }]
      });
      if (!chosenPath) return false;
      const path = chosenPath.toLowerCase().endsWith(".imagesage") ? chosenPath : `${chosenPath}.imagesage`;
      const revision = document.revision;
      await runFileTask(`Saving ${fileName(path)}…`, async () => {
        const { manifest, tiles } = createManifest(
          document.surface.width,
          document.surface.height,
          document.origin,
          document.history,
          document.historyIndex,
          document.createdAt,
          { base: document.base, baseAdjust: document.baseAdjust }
        );
        const imageDataUrl = await canvasToDataUrl(document.surface);
        /** Layers go to the app one at a time; older documents that are not all layers yet go in one message. */
        if (!await saveDocumentFile(document, path, imageDataUrl)) {
          await invoke("save_imagesage_document", {
            path,
            manifestJson: JSON.stringify(manifest),
            dataUrl: imageDataUrl,
            historyTiles: tiles
          });
        }
      });
      updateDocument(documentId, { path, name: fileName(path), savedRevision: revision });
      return true;
    } catch (error) {
      showNotice({ tone: "error", message: String(error) });
      return false;
    } finally {
      updateDocument(documentId, { saving: false });
    }
  }, [runFileTask, showNotice, updateDocument]);

  /** Saves a video slideshow as an MP4 file next to where images are exported. */
  const exportVideo = useCallback(async (documentId: string, video: Blob) => {
    if (!isTauri()) {
      showNotice({ tone: "error", message: "Exporting is available in the Image Sage desktop app." });
      return false;
    }
    const document = documentsRef.current.find((candidate) => candidate.id === documentId);
    if (!document) return false;
    const chosenPath = await save({
      title: "Export video slideshow",
      defaultPath: inLastExportFolder(`${document.name.replace(/\.[^.]+$/, "")} slideshow.mp4`),
      filters: [{ name: "MP4 video", extensions: ["mp4"] }]
    });
    if (!chosenPath) return false;
    const path = chosenPath.toLowerCase().endsWith(".mp4") ? chosenPath : `${chosenPath}.mp4`;
    lastExportFolder = folderOf(path);
    await runFileTask(`Exporting ${fileName(path)}…`, async () => {
      /** The video goes to Rust as a data URL; the file reader makes it without a slow loop over the bytes. */
      const dataUrl = await new Promise<string>((resolve, reject) => {
        const reader = new FileReader();
        reader.onload = () => resolve(String(reader.result));
        reader.onerror = () => reject(reader.error ?? new Error("Could not read the video."));
        reader.readAsDataURL(video);
      });
      await invoke("save_image", { path, dataUrl });
    });
    showNotice({
      tone: "success",
      message: "Exported",
      file: path,
      sticky: true,
      documentId,
      actions: [
        { label: "Play", keepOpen: true, run: () => void invoke("play_video", { path }).catch((error) => showNotice({ tone: "error", message: String(error) })) },
        { label: "OK", run: () => {} }
      ]
    });
    return true;
  }, [runFileTask, showNotice]);

  const exportImage = useCallback(async (documentId: string, dataUrl: string, format: SaveFormat) => {
    const extension = format === "png" ? "png" : "jpg";
    if (!isTauri()) {
      showNotice({ tone: "error", message: "Exporting is available in the Image Sage desktop app." });
      return false;
    }
    const document = documentsRef.current.find((candidate) => candidate.id === documentId);
    if (!document) return false;
    let sequence = 1;
    try {
      const stored = Number.parseInt(localStorage.getItem(SAVE_SEQUENCE_KEY) || "1", 10);
      if (Number.isFinite(stored) && stored > 0) sequence = stored;
    } catch {
      /* The counter only suggests a default file name. */
    }
    const defaultPath = document.path
      ? document.path.replace(/\.imagesage$/i, `.${extension}`)
      : `Image Sage ${sequence}.${extension}`;
    const chosenPath = await save({
      title: "Export image",
      defaultPath: inLastExportFolder(defaultPath),
      filters: [format === "png"
        ? { name: "PNG image", extensions: ["png"] }
        : { name: "JPEG image", extensions: ["jpg", "jpeg"] }]
    });
    if (!chosenPath) return false;
    const path = /\.[a-z0-9]+$/i.test(chosenPath) ? chosenPath : `${chosenPath}.${extension}`;
    lastExportFolder = folderOf(path);
    await runFileTask(`Exporting ${fileName(path)}…`, () => invoke("save_image", { path, dataUrl }));
    try { localStorage.setItem(SAVE_SEQUENCE_KEY, String(sequence + 1)); } catch { /* See above. */ }
    showNotice({ tone: "success", message: `Exported ${path}`, documentId });
    return true;
  }, [runFileTask, showNotice]);

  /**
   * Exports each layer as its own PNG file in a folder the user picks. The
   * files are named "<image> 01 <layer>.png", bottom layer first; files of an
   * earlier export with the same names are replaced. Layers are drawn and
   * written one at a time, so a large image does not hold all of them at once.
   */
  const exportLayers = useCallback(async (documentId: string, layers: LayerExport[]) => {
    if (!isTauri()) {
      showNotice({ tone: "error", message: "Exporting is available in the Image Sage desktop app." });
      return false;
    }
    const document = documentsRef.current.find((candidate) => candidate.id === documentId);
    if (!document || !layers.length) return false;
    const folder = await open({
      title: "Export all layers to a folder",
      directory: true,
      multiple: false,
      defaultPath: lastExportFolder ?? (document.path ? folderOf(document.path) : undefined)
    });
    if (typeof folder !== "string") return false;
    lastExportFolder = folder.replace(/[\\/]+$/, "");
    const prefix = safeFileName(document.name.replace(/\.[^.]+$/, "")) || "Image Sage";
    const digits = Math.max(2, String(layers.length).length);
    try {
      await runFileTask(`Exporting ${layers.length} layers…`, async () => {
        for (const [index, layer] of layers.entries()) {
          const name = `${prefix} ${String(index + 1).padStart(digits, "0")} ${safeFileName(layer.name) || "Layer"}.png`;
          await invoke("save_image", { path: `${lastExportFolder}\\${name}`, dataUrl: await layer.render() });
        }
      });
    } catch (error) {
      showNotice({ tone: "error", message: String(error) });
      return false;
    }
    showNotice({ tone: "success", message: `Exported ${layers.length} layers to ${lastExportFolder}`, documentId });
    return true;
  }, [runFileTask, showNotice]);

  /**
   * File, Export Layer Videos: asks for a folder, then makes
   * `LAYER_VIDEO_COUNT` clips of 5 seconds from each layer, one at a time,
   * and writes each clip as soon as it is complete. The files are named
   * "<image>-<layer number>-<clip number>.webm". The run does not block the
   * window: a bar below the tabs shows the progress and has Cancel. Cancel
   * stops the clip that runs and makes no more; the finished files stay.
   */
  const exportLayerVideos = useCallback(async (documentId: string, size: string, prepare: () => Promise<LayerVideoSource[]>) => {
    if (!isTauri()) {
      showNotice({ tone: "error", message: "Exporting is available in the Image Sage desktop app." });
      return;
    }
    const document = documentsRef.current.find((candidate) => candidate.id === documentId);
    if (!document) return;
    if (videoExportRef.current.running) {
      showNotice({ tone: "error", message: "Image Sage makes layer videos now. Wait until they are done, or cancel the video export." });
      return;
    }
    const status = await localStatus().catch(() => null);
    if (!localModelReady(status, VIDEO_FROM_PICTURE)) {
      showNotice({ tone: "error", message: "Choose the Wan 2.2 image-to-video files first. Open File, Settings, Local." });
      return;
    }
    const picked = await open({
      title: "Export layer videos to a folder",
      directory: true,
      multiple: false,
      defaultPath: lastExportFolder ?? (document.path ? folderOf(document.path) : undefined)
    });
    if (typeof picked !== "string" || videoExportRef.current.running) return;
    const folder = picked.replace(/[\\/]+$/, "");
    lastExportFolder = folder;
    const prefix = safeFileName(document.name.replace(/\.[^.]+$/, "")) || "Image Sage";
    const run = videoExportRef.current;
    run.running = true;
    run.cancelled = false;
    let made = 0;
    let total = 0;
    try {
      const layers = await runFileTask("Preparing the layer videos…", prepare);
      total = layers.length * LAYER_VIDEO_COUNT;
      for (const [index, layer] of layers.entries()) {
        for (let clip = 1; clip <= LAYER_VIDEO_COUNT; clip += 1) {
          if (run.cancelled) throw new Error(CANCELLED_MESSAGE);
          const requestId = crypto.randomUUID();
          run.requestId = requestId;
          const shown = { name: prefix, layer: index + 1, layers: layers.length, clip, made, total };
          setVideoExport({ ...shown, progress: 0 });
          await makeLocalVideo(requestId, {
            model: VIDEO_FROM_PICTURE,
            prompt: layer.prompt,
            size,
            frames: clipFrames(5),
            image: layer.image,
            saveTo: `${folder}\\${prefix}-${index + 1}-${clip}.webm`
          }, (progress) => {
            if (progress.stage !== "partial" && progress.progress != null) setVideoExport({ ...shown, progress: progress.progress });
          });
          made += 1;
        }
      }
      showNotice({ tone: "success", message: `Exported ${made} videos to ${folder}` });
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      const kept = made ? ` ${made} of ${total} videos are in ${folder}.` : "";
      if (message === CANCELLED_MESSAGE) showNotice({ tone: "success", message: `The video export was cancelled.${kept}` });
      else showNotice({ tone: "error", message: `${message}${kept}` });
    } finally {
      run.running = false;
      run.requestId = null;
      setVideoExport(null);
    }
  }, [runFileTask, showNotice]);

  /** Cancel in the video export bar: stops the clip that runs; the run then makes no more. */
  const cancelVideoExport = useCallback(() => {
    videoExportRef.current.cancelled = true;
    if (videoExportRef.current.requestId) void cancelAiRequest(videoExportRef.current.requestId);
  }, []);

  const requestCloseDocument = useCallback((documentId: string) => {
    const document = documentsRef.current.find((candidate) => candidate.id === documentId);
    if (!document) return;
    if (document.saving) {
      showNotice({ tone: "error", message: `Wait for ${document.name} to finish saving before closing it.` });
      return;
    }
    if (isDocumentDirty(document) || document.busy) {
      setPendingCloseDocumentId(documentId);
      return;
    }
    removeDocument(documentId);
  }, [removeDocument, showNotice]);

  const confirmCloseDocument = useCallback(() => {
    const documentId = pendingCloseDocumentId;
    setPendingCloseDocumentId(null);
    if (documentId) removeDocument(documentId);
  }, [pendingCloseDocumentId, removeDocument]);

  /** Save in the close dialog: the image closes only when its save finishes; Cancel in the save dialog keeps it open. */
  const saveAndCloseDocument = useCallback(async () => {
    const documentId = pendingCloseDocumentId;
    setPendingCloseDocumentId(null);
    if (documentId && await saveDocument(documentId)) removeDocument(documentId);
  }, [pendingCloseDocumentId, removeDocument, saveDocument]);

  /** The user chose to discard unsaved work, so its recovery copies go too. */
  const quitWithoutSaving = useCallback(async () => {
    await Promise.all(documentsRef.current.map((document) => removeRecovery(document.id).catch(() => {})));
    await getCurrentWindow().destroy();
  }, []);

  /**
   * Save all in the quit dialog: each image with unsaved changes is shown and
   * saved in turn. A cancelled or failed save stops the quit, so nothing is lost.
   */
  const saveAllAndQuit = useCallback(async () => {
    setQuitPending(false);
    for (const document of documentsRef.current.filter(isDocumentDirty)) {
      setActiveDocumentId(document.id);
      if (!await saveDocument(document.id)) return;
    }
    await quitWithoutSaving();
  }, [quitWithoutSaving, saveDocument]);

  const openFile = useCallback(() => {
    if (!isTauri()) {
      showNotice({ tone: "error", message: "Opening files is available in the Image Sage desktop app." });
      return;
    }
    setOpenDialogOpen(true);
  }, [showNotice]);

  /** Browser-only layout development: lets the console load a test image without the desktop shell. */
  useEffect(() => {
    if (!import.meta.env.DEV || isTauri()) return;
    const devWindow = window as unknown as { imagesageDevOpen?: (dataUrl: string) => Promise<void> };
    devWindow.imagesageDevOpen = async (dataUrl: string) => {
      addDocument({
        name: "Dev.imagesage",
        path: null,
        createdAt: new Date().toISOString(),
        origin: { kind: "imported", fileName: "dev.png" },
        surface: await canvasFromDataUrl(dataUrl),
        history: [],
        historyIndex: 0,
        startsDirty: false
      });
    };
    return () => { delete devWindow.imagesageDevOpen; };
  }, [addDocument]);

  const openHelp = useCallback(() => {
    void invoke("help_open", {}).catch((error) => showNotice({ tone: "error", message: String(error) }));
  }, [showNotice]);

  /** F1 opens the help window. */
  useEffect(() => {
    if (!isTauri()) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "F1") return;
      event.preventDefault();
      openHelp();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [openHelp]);

  /**
   * Dev only: makes the help pictures (src/help/capture.ts). The run opens a
   * sample image in a new tab and closes it again; other open images stay.
   */
  const captureHelp = useCallback(async (only?: string, sample?: string) => {
    if (!import.meta.env.DEV || !isTauri()) return;
    const { captureHelpShots, sampleImage } = await import("./help/capture");
    const sampleId = "help-sample";
    const log = (message: string) => import.meta.hot?.send("imagesage:log", { message });
    const result = await captureHelpShots({
      isEmpty: () => documentsRef.current.length === 0,
      openSample: async () => {
        addDocument({
          id: sampleId,
          name: "Sunset.imagesage",
          path: null,
          createdAt: new Date().toISOString(),
          origin: { kind: "imported", fileName: sample ? "Cabin.png" : "Sunset.png" },
          /** `sample` is a picture in the project folder, which the dev server serves by its path. */
          surface: sample ? await canvasFromDataUrl(sample) : sampleImage(),
          history: [],
          historyIndex: 0,
          startsDirty: false
        });
      },
      closeSample: () => removeDocument(sampleId)
    }, log, only);
    showNotice({ tone: result.failed ? "error" : "success", message: `Help pictures: ${result.made} made, ${result.failed} failed. The dev log shows each one.` });
  }, [addDocument, removeDocument, showNotice]);

  useEffect(() => {
    const hot = import.meta.hot;
    if (!hot || !isTauri()) return;
    const run = (data: { only?: string; sample?: string }) => void captureHelp(data?.only || undefined, data?.sample || undefined);
    /** The layout check (see vite.config.ts) needs the help window open at the chapter. */
    const preview = (data: { chapter?: string }) => void invoke("help_open", { chapter: data?.chapter || null, quiet: true }).catch(() => {});
    hot.on("imagesage:help-shots", run);
    hot.on("imagesage:help-preview", preview);
    return () => {
      hot.off("imagesage:help-shots", run);
      hot.off("imagesage:help-preview", preview);
    };
  }, [captureHelp]);

  const openConnect = useCallback(() => setConnectSection("new"), []);
  const openLocalSettings = useCallback(() => setConnectSection("local"), []);
  const dirtyCount = documents.filter(isDocumentDirty).length;

  /** A File menu command for the active editor; only that editor receives it. */
  const [editorCommand, setEditorCommand] = useState<EditorCommand | null>(null);
  const activeDocument = documents.find((document) => document.id === activeDocumentId) ?? null;
  const sendCommand = (name: EditorCommand["name"]) => {
    if (activeDocument) setEditorCommand({ name, documentId: activeDocument.id, nonce: Date.now() });
  };
  const menus: Menu[] = [
    {
      id: "file",
      label: "File",
      items: [
        { label: "New Image…", icon: <FilePlus size={15} />, run: () => setNewImageOpen(true) },
        { label: "Open…", icon: <FolderOpen size={15} />, disabled: opening, run: () => void openFile() },
        "separator",
        { label: "Save", icon: <FloppyDisk size={15} />, shortcut: "Ctrl+S", disabled: !activeDocument || activeDocument.saving, run: () => activeDocument && void saveDocument(activeDocument.id) },
        { label: "Save As…", shortcut: "Ctrl+Shift+S", disabled: !activeDocument || activeDocument.saving, run: () => activeDocument && void saveDocument(activeDocument.id, true) },
        "separator",
        { label: "Import Image…", icon: <DownloadSimple size={15} />, disabled: !activeDocument, run: () => sendCommand("import-image") },
        { label: "Export Image…", icon: <ImageSquare size={15} />, shortcut: "Ctrl+E", disabled: !activeDocument, run: () => sendCommand("export-image") },
        { label: "Export All Layers…", icon: <Stack size={15} />, disabled: !activeDocument, run: () => sendCommand("export-layers") },
        { label: "Export Video Slideshow…", icon: <FilmStrip size={15} />, disabled: !activeDocument, run: () => sendCommand("export-video") },
        { label: "Export Layer Videos…", icon: <VideoCamera size={15} />, disabled: !activeDocument, run: () => sendCommand("export-layer-videos") },
        "separator",
        { label: "Settings…", icon: <GearSix size={15} />, run: openConnect }
      ]
    },
    {
      id: "edit",
      label: "Edit",
      items: [
        { label: "Undo", icon: <ArrowCounterClockwise size={15} />, shortcut: "Ctrl+Z", disabled: !activeDocument, run: () => sendCommand("undo") },
        { label: "Redo", icon: <ArrowClockwise size={15} />, shortcut: "Ctrl+Y", disabled: !activeDocument, run: () => sendCommand("redo") },
        "separator",
        { label: "Snapshot Visible Layers", icon: <Camera size={15} />, shortcut: "Ctrl+Alt+S", disabled: !activeDocument, run: () => sendCommand("snapshot") },
        { label: "Animate Layer…", icon: <VideoCamera size={15} />, disabled: !activeDocument, run: () => sendCommand("animate-layer") },
        { label: "Inspect Layer…", icon: <MagnifyingGlass size={15} />, disabled: !activeDocument, run: () => sendCommand("inspect-layer") },
        { label: "Use Settings From JSON…", icon: <ClipboardText size={15} />, disabled: !activeDocument, run: () => sendCommand("paste-settings") },
        "separator",
        { label: "Image Size…", icon: <ArrowsOut size={15} />, disabled: !activeDocument, run: () => sendCommand("image-size") },
        { label: "Canvas Size…", icon: <CornersOut size={15} />, disabled: !activeDocument, run: () => sendCommand("canvas-size") }
      ]
    },
    {
      id: "help",
      label: "Help",
      items: [
        { label: "Image Sage Help", icon: <Question size={15} />, shortcut: "F1", run: openHelp },
        { label: "Keyboard shortcuts", icon: <Keyboard size={15} />, run: () => setShortcutsOpen(true) },
        "separator",
        { label: "About Image Sage", icon: <Info size={15} />, run: () => setAboutOpen(true) },
        ...(import.meta.env.DEV ? ["separator" as const, { label: "Capture Help Pictures", icon: <Camera size={15} />, run: () => void captureHelp() }] : [])
      ]
    }
  ];

  return (
    <main className="app-shell">
      <TitleBar
        updateAvailable={startupUpdate !== null}
        onAbout={() => setAboutOpen(true)}
        end={(
          <button
            className="ai-status"
            type="button"
            onClick={openConnect}
            data-help={`Settings: OpenAI API key. Charged through Image Sage today: ${formatUsd(spend.today)}. This month: ${formatUsd(spend.month)}. Use in other apps is not counted.`}
          >
            <span className="ai-status-dots">
              <span className={openaiReady ? "connected" : ""}><i aria-hidden="true" /> OpenAI</span>
            </span>
            {spend.month > 0 && <span className="ai-status-spend">{formatUsd(spend.month)} this month</span>}
          </button>
        )}
      />
      <MenuBar menus={menus} />

      {documents.length > 0 && (
        <div className="doc-tabs" role="tablist" aria-label="Open images">
          {documents.map((document) => {
            const active = document.id === activeDocumentId;
            const dirty = isDocumentDirty(document);
            const label = document.path ? document.name.replace(/\.imagesage$/i, "") : document.origin.kind === "imported" ? document.origin.fileName : "New Image";
            const spent = documentSpend(document);
            /** On the active tab of a saved image, a click on the name opens its folder in File Explorer. */
            const revealPath = active ? document.path : undefined;
            return (
              <div className={`doc-tab ${active ? "active" : ""}`} key={document.id}>
                <button
                  id={`image-tab-${document.id}`}
                  type="button"
                  className="doc-tab-select"
                  role="tab"
                  aria-selected={active}
                  aria-controls={`image-panel-${document.id}`}
                  aria-label={dirty ? `${label}, unsaved changes` : label}
                  data-help={revealPath ? `${revealPath} (click the name to open its folder)` : document.path ?? label}
                  onClick={(event) => {
                    if (revealPath && (event.target as HTMLElement).closest(".doc-tab-name")) {
                      void invoke("reveal_file", { path: revealPath }).catch((error) => showNotice({ tone: "error", message: String(error) }));
                      return;
                    }
                    setActiveDocumentId(document.id);
                  }}
                >
                  {document.busy && <SpinnerGap className="spin doc-tab-busy" size={13} />}
                  <span>
                    <strong className={`doc-tab-name ${revealPath ? "revealable" : ""}`}>{label}</strong>
                    {dirty && <i className="doc-tab-dirty" aria-hidden="true">*</i>}
                    {spent > 0 && <span className="doc-tab-spend"> ({formatUsd(spent)})</span>}
                  </span>
                </button>
                <button
                  type="button"
                  className="doc-tab-close"
                  aria-label={`Close ${label}`}
                  data-help={document.saving ? "Saving…" : `Close ${label}`}
                  disabled={document.saving}
                  onClick={() => requestCloseDocument(document.id)}
                >
                  {document.saving ? <SpinnerGap className="spin" size={13} /> : <X size={13} weight="bold" />}
                </button>
              </div>
            );
          })}
        </div>
      )}

      {videoExport && (
        <div className="video-export-bar" role="status">
          <SpinnerGap className="spin" size={15} />
          <span>Layer videos of {videoExport.name}: layer {videoExport.layer} of {videoExport.layers}, video {videoExport.clip} of {LAYER_VIDEO_COUNT}. {videoExport.made} of {videoExport.total} are done.</span>
          <div className="about-update-progress"><i style={{ width: `${Math.round(videoExport.progress * 100)}%` }} /></div>
          <button className="button secondary" onClick={cancelVideoExport}>Cancel</button>
        </div>
      )}

      <div className="app-content">
        {documents.length === 0 && (
          <section className="empty-state">
            <div className="empty-above">
              <div className="empty-icon"><div className="empty-glow" /><img src="/app-icon.png" alt="" /></div>
            </div>
            <h1>Prompt. Refine. Repeat.</h1>
            <div className="empty-below">
              <p className="empty-copy">
                Open or generate images in layers.<br />
                Edit using professional-grade tools.<br />
                Export images and slideshows.
              </p>
              <div className="empty-actions">
                <button className="button primary large" onClick={() => setNewImageOpen(true)}>
                  <FilePlus size={19} weight="bold" /> New Image
                </button>
                <button className="button secondary large" onClick={openFile}>
                  <FolderOpen size={19} weight="bold" /> Open image
                </button>
              </div>
              {!openaiReady && isTauri() && (
                <button className="empty-connect" onClick={openConnect}>
                  Add your OpenAI API key to start
                </button>
              )}
            </div>
          </section>
        )}
        {documents.map((document) => (
          <DocumentPanel
            key={document.id}
            document={document}
            active={document.id === activeDocumentId}
            settings={settings}
            openaiConnected={keyStatuses.openai.connected}
            onRequestOpenAiSettings={openConnect}
            readyLocalModels={localModels}
            onRequestLocalSettings={openLocalSettings}
            localConfig={localState?.config ?? null}
            loraBaseModels={localState?.loraBaseModels ?? NO_BASE_MODELS}
            onChooseLoras={chooseLoras}
            onSettingsChange={setSettings}
            onCommit={commitHistory}
            onBusyChange={setBusy}
            onSave={saveDocument}
            onExport={exportImage}
            onExportVideo={exportVideo}
            onExportLayers={exportLayers}
            onExportLayerVideos={exportLayerVideos}
            videoExportRunning={videoExport !== null}
            onNotice={noticeFor(document.id)}
            onFileTask={runFileTask}
            command={editorCommand?.documentId === document.id ? editorCommand : null}
          />
        ))}
      </div>

      {/* With an image open, the message sits in a frame the size of the work area, so it slides in and out at the work area's right edge. */}
      {shownNotice && (() => {
        const message = (
          <div key={shownNotice.message} className={`notice ${shownNotice.tone} ${noticePlace ? "corner" : ""} ${noticeLeaving ? "leaving" : ""}`} onPointerEnter={() => setNoticeHovered(true)} onPointerLeave={() => setNoticeHovered(false)}>
            {shownNotice.tone === "success" ? <CheckCircle size={19} weight="fill" /> : shownNotice.tone === "warning" ? <Warning size={19} weight="fill" /> : <WarningCircle size={19} weight="fill" />}
            <span>
              {shownNotice.message}
              {shownNotice.file && (
                <>
                  {" "}
                  <button
                    className="notice-file"
                    onClick={() => void invoke("reveal_file", { path: shownNotice.file }).catch((error) => showNotice({ tone: "error", message: String(error) }))}
                    data-help="Open the folder in File Explorer"
                  >
                    {shownNotice.file}
                  </button>
                </>
              )}
            </span>
            {shownNotice.actions?.map((item) => (
              <button
                key={item.label}
                className="notice-action"
                onClick={() => {
                  item.run();
                  if (!item.keepOpen) setNotice(null);
                }}
              >
                {item.label}
              </button>
            ))}
            {shownNotice.action && (
              <button
                className="notice-action"
                onClick={() => {
                  shownNotice.action!.run();
                  setNotice(null);
                }}
              >
                {shownNotice.action.label}
              </button>
            )}
            <button onClick={() => setNotice(null)} aria-label="Dismiss" data-help="Close">×</button>
          </div>
        );
        return noticePlace ? <div className="notice-frame" style={noticePlace}>{message}</div> : message;
      })()}

      {fileTasks.length > 0 && (
        <div className="file-task-overlay" role="status" aria-live="polite">
          <div className="file-task-card">
            <SpinnerGap className="spin" size={22} />
            <span>{fileTasks[fileTasks.length - 1].label}</span>
          </div>
        </div>
      )}


      {(pendingCloseDocument || quitPending) && (
        <div
          className="confirm-overlay"
          role="presentation"
          onPointerDown={() => { setPendingCloseDocumentId(null); setQuitPending(false); }}
        >
          <div
            className="confirm-dialog"
            role="dialog"
            aria-modal="true"
            aria-labelledby="close-image-title"
            onPointerDown={(event) => event.stopPropagation()}
          >
            <div className="confirm-icon"><WarningCircle size={22} weight="fill" /></div>
            <div className="confirm-copy">
              {quitPending ? (
                <>
                  <h2 id="close-image-title">Quit Image Sage?</h2>
                  <p>{dirtyCount === 1 ? "One image has" : `${dirtyCount} images have`} unsaved changes or a running AI edit. Quitting discards them.</p>
                </>
              ) : (
                <>
                  <h2 id="close-image-title">Close {pendingCloseDocument?.path ? pendingCloseDocument.name : "this image"}?</h2>
                  <p>{pendingCloseDocument?.busy ? "An AI edit is still running. " : ""}Unsaved changes will be lost.</p>
                </>
              )}
            </div>
            <div className="confirm-actions">
              <button autoFocus className="button secondary" onClick={() => { setPendingCloseDocumentId(null); setQuitPending(false); }}>
                Cancel
              </button>
              <button
                className="button danger"
                onClick={() => quitPending ? void quitWithoutSaving() : confirmCloseDocument()}
              >
                {quitPending ? "Quit without saving" : "Close without saving"}
              </button>
              {(quitPending ? dirtyCount > 0 : pendingCloseDocument !== null && isDocumentDirty(pendingCloseDocument)) && (
                <button
                  className="button primary"
                  onClick={() => quitPending ? void saveAllAndQuit() : void saveAndCloseDocument()}
                  data-help={quitPending ? "Save each image with unsaved changes, then quit" : "Save the image, then close it"}
                >
                  {quitPending ? (dirtyCount === 1 ? "Save and quit" : "Save all and quit") : "Save and close"}
                </button>
              )}
            </div>
          </div>
        </div>
      )}

      {pendingImport && (
        <div className="confirm-overlay" role="presentation">
          <div className="confirm-dialog" role="dialog" aria-modal="true" aria-labelledby="scale-image-title">
            <div className="confirm-icon"><WarningCircle size={22} weight="fill" /></div>
            <div className="confirm-copy">
              <h2 id="scale-image-title">Scale down {fileName(pendingImport.path)}?</h2>
              <p>
                The image is {pendingImport.surface.width} × {pendingImport.surface.height}. GPT Image can edit a whole image of up to
                3840 px per side and about 8.3 megapixels. Scale it down to {pendingImport.target.width} × {pendingImport.target.height}?
                If you keep the full size, edits are sent at a smaller size and come back softer.
              </p>
            </div>
            <div className="confirm-actions">
              <button className="button secondary" onClick={() => finishImport(false)}>Keep full size</button>
              <button autoFocus className="button primary" onClick={() => finishImport(true)}>
                Scale down to {pendingImport.target.width} × {pendingImport.target.height}
              </button>
            </div>
          </div>
        </div>
      )}

      {newImageOpen && (
        <NewImageDialog onCancel={() => setNewImageOpen(false)} onCreate={createBlank} />
      )}
      {connectSection && (
        <ConnectDialog
          initialSection={connectSection}
          statuses={keyStatuses}
          generateModel={settings.generateModel}
          onStatusChange={setKeyStatus}
          localStatus={localState}
          onLocalStatusChange={setLocalState}
          onClose={() => setConnectSection(null)}
        />
      )}
      {openDialogOpen && (
        <OpenDialog
          onCancel={() => setOpenDialogOpen(false)}
          onOpen={(path) => {
            setOpenDialogOpen(false);
            void openPath(path);
          }}
        />
      )}
      {shortcutsOpen && <ShortcutsDialog onClose={() => setShortcutsOpen(false)} />}
      {aboutOpen && (
        <AboutDialog version={appVersion} initialUpdateInfo={startupUpdate} onClose={() => setAboutOpen(false)} />
      )}
      <Tooltips />
    </main>
  );
}
