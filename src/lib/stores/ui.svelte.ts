import { api, type GuardStatus, type LimitsStatus, type Settings, type TorrentDetails } from "../api";
import { chosenLanguage, setLanguage, t, td } from "../i18n.svelte";
import { mergeLines } from "../drafts";
import { settingsSaver, within, type Patch } from "../settingsSaver";

function remembered<T extends string | number | boolean>(key: string, fallback: T): T {
  try {
    const raw = localStorage.getItem(key);
    if (raw === null) return fallback;
    if (typeof fallback === "number") return (Number(raw) || fallback) as T;
    if (typeof fallback === "boolean") return (raw === "1") as T;
    return raw as T;
  } catch {
    return fallback;
  }
}

function remember(key: string, value: string | number | boolean) {
  try {
    localStorage.setItem(key, typeof value === "boolean" ? (value ? "1" : "0") : String(value));
  } catch {
    /* private mode: just don't remember */
  }
}

export type DetailTab = "overview" | "files" | "peers" | "trackers";

export interface Toast {
  id: number;
  text: string;
  kind: "info" | "error";
  /** Technical text shown by the Details button. */
  detail?: string;
}

export interface DraftFile {
  name: string;
  bytes: number[];
}

const save = settingsSaver<Settings>(
  () => api.getSettings(),
  (patch) => api.patchSettings(patch),
  undefined,
  undefined,
  // A save given up on has now landed or been rolled back.
  () => void ui.rereadSettings(),
);

let nextToast = 1;

/** App-level UI state that is not torrent data: dialogs, menus, toasts, settings. */
class Ui {
  toasts = $state<Toast[]>([]);
  settings = $state<Settings | null>(null);

  addOpen = $state(false);
  draftMagnets = $state("");
  // Raw: deep state turns every byte of a .torrent into a proxy, which freezes the window for large files.
  draftFiles = $state.raw<DraftFile[]>([]);

  removeTarget = $state<{ id: string; name: string } | null>(null);
  settingsOpen = $state(false);
  /** A tab the settings dialog should open on (consumed when it opens). */
  settingsTab = $state<string | null>(null);
  openSettings(tab?: string) {
    this.settingsTab = tab ?? null;
    this.settingsOpen = true;
  }
  goalTarget = $state<{ id: string; name: string } | null>(null);
  limitTarget = $state<{ id: string; name: string } | null>(null);
  tagTarget = $state<{ id: string; name: string } | null>(null);
  /** The per-torrent settings of a simulator plugin (asked when it is switched on, or from its menu entry). */
  simTarget = $state<{ plugin: string; pluginName: string; id: string; name: string; enabled: boolean; fields: import("../api").PluginField[] } | null>(null);
  simStatsTarget = $state<{ plugin: string; pluginName: string; id: string; name: string } | null>(null);
  /** Torrents a simulator plugin is simulating, by info hash, with the plugin's own short status (for the list badge). */
  simulated = $state<Record<string, string>>({});
  paletteOpen = $state(false);
  ratioOpen = $state(false);
  searchOpen = $state(false);
  /** A newer version waiting for the user's go-ahead. */
  update = $state<import("../api").UpdateInfo | null>(null);
  menu = $state<{ x: number; y: number; id: string } | null>(null);

  // Detail panel (remembered per viewer, not part of app settings).
  detailOpen = $state(remembered<boolean>("drift.detailOpen", true));
  detailHeight = $state(remembered<number>("drift.detailHeight", 260));
  detailTab = $state<DetailTab>(remembered<string>("drift.detailTab", "overview") as DetailTab);
  details = $state.raw<TorrentDetails | null>(null);

  setDetailOpen(open: boolean) {
    this.detailOpen = open;
    remember("drift.detailOpen", open);
  }
  setDetailHeight(px: number) {
    this.detailHeight = px;
    remember("drift.detailHeight", px);
  }
  setDetailTab(tab: DetailTab) {
    this.detailTab = tab;
    remember("drift.detailTab", tab);
  }

  toast(text: string, kind: Toast["kind"] = "info", detail?: string) {
    const id = nextToast++;
    this.toasts = [...this.toasts, { id, text, kind, detail }];
    // An error with details stays long enough to reach for the button.
    setTimeout(() => (this.toasts = this.toasts.filter((t) => t.id !== id)), kind === "error" ? (detail ? 15000 : 6000) : 3500);
  }

  /** Shows a failed call as an error toast, with a Details button when the backend gave technical text. */
  fail(e: unknown) {
    this.toast(errorText(e), "error", errorDetail(e));
  }

  /** The technical text dialog. */
  detailView = $state<{ title: string; text: string } | null>(null);

  openAdd(magnets = "", files: DraftFile[] = []) {
    // Sources opened while the dialog is up join what it holds.
    this.draftMagnets = this.addOpen ? mergeLines(this.draftMagnets, magnets) : magnets;
    this.draftFiles = this.addOpen ? [...this.draftFiles, ...files] : files;
    this.addOpen = true;
  }

  async loadSettings() {
    this.settings = await api.getSettings();
    await this.followLanguage();
    void this.pushNativeText();
  }

  /** The tray menu and the "download complete" notice are drawn by the system: hand them their words. */
  private async pushNativeText() {
    try {
      await api.setNativeText({ show: t("Show Drift"), settings: t("Settings"), quit: t("Quit"), complete: t("Download complete") });
    } catch {
      /* the menu keeps its English words */
    }
  }

  /** The saved language is the truth: whenever settings are read or saved, the window switches to it if it shows another. */
  private async followLanguage() {
    const pref = this.settings?.language;
    if (pref && pref !== chosenLanguage()) {
      await setLanguage(pref);
      void this.pushNativeText();
    }
  }

  /** Bumped when the backend refuses a settings change, so inputs remount showing the values actually in use. */
  settingsRev = $state(0);

  /** Resolves to true when the change was accepted. */
  async saveSettings(patch: Patch<Settings>): Promise<boolean> {
    if (!this.settings) return false;
    try {
      this.settings = await save(patch);
      void this.followLanguage();
      void this.refreshLimits();
      return true;
    } catch (e) {
      this.toast(td((e as { message?: string }).message ?? t("Couldn't save your settings.")), "error");
      await this.rereadSettings();
      return false;
    }
  }

  /** Shows the settings actually in force, after a save that was refused or given up on. */
  async rereadSettings() {
    try {
      this.settings = await within(api.getSettings());
      void this.followLanguage();
      void this.refreshLimits();
    } catch {
      /* keep what we have */
    }
    this.settingsRev++;
  }

  guard = $state<GuardStatus>({ state: "off", paused: 0 });
  limits = $state<LimitsStatus>({ scheduled: false, down_bps: null, up_bps: null });

  /** Updates the list badges from what the simulator plugins said (also used by the torrent menu, which asks them anyway). */
  applySimulated(states: import("../api").SimulatorState[]) {
    // A plugin that didn't answer would drop its badges for a moment: keep the last ones until everyone answers.
    if (states.some((s) => !s.ok)) return;
    const m: Record<string, string> = {};
    for (const s of states) for (const sel of s.selections) if (sel.enabled) m[sel.info_hash] = sel.label ?? t("{name} is simulating this torrent", { name: s.name });
    if (JSON.stringify(m) !== JSON.stringify(this.simulated)) this.simulated = m;
  }

  async refreshSimulated() {
    try {
      this.applySimulated(await api.simulatorStates());
    } catch {
      /* the badges keep their last state */
    }
  }

  async refreshLimits() {
    try {
      this.limits = await api.limitsStatus();
    } catch {
      /* the status bar just keeps its last value */
    }
  }
}

export const ui = new Ui();

export function errorDetail(e: unknown): string | undefined {
  const d = (e as { detail?: unknown })?.detail;
  return typeof d === "string" && d.trim() ? d : undefined;
}

export function errorText(e: unknown): string {
  const m = (e as { message?: unknown })?.message;
  return typeof m === "string" ? td(m) : t("Something went wrong. Try again.");
}
