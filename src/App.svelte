<script lang="ts">
  import { onMount } from "svelte";
  import mark from "./mark.png";
  import DevicePanel from "./DevicePanel.svelte";
  import { invoke } from "@tauri-apps/api/core";
  import { listen, type UnlistenFn } from "@tauri-apps/api/event";

  interface SyncStatus {
    phase: string;
    message: string;
    connected: boolean;
    busy: boolean;
    pending: number;
  }

  interface Settings {
    root: string;
    layout: string;
    coordinator_url: string;
    has_coordinator_token: boolean;
    auto_sync: boolean;
    mobile_data: boolean;
    retention_days: number;
    delete_after_upload: boolean;
    platform: "macos" | "android";
    autostart: boolean;
    drive_connected: boolean;
    oauth_configured: boolean;
  }

  type EditableSettings = Pick<
    Settings,
    "root" | "layout" | "coordinator_url" | "auto_sync" | "autostart" | "mobile_data" | "delete_after_upload"
  > & { retention_days: number | undefined };

  let status = $state<SyncStatus>({
    phase: "idle",
    message: "同期状態を確認しています。",
    connected: false,
    busy: false,
    pending: 0,
  });
  let current = $state<Settings | null>(null);
  let form = $state<EditableSettings>({
    root: "HiDock P1",
    layout: "YYYY/YYYY-MM-DD",
    coordinator_url: "",
    auto_sync: true,
    mobile_data: false,
    autostart: false,
    retention_days: 0,
    delete_after_upload: false,
  });
  let coordinatorToken = $state("");
  let action = $state<"save" | "oauth" | "sync" | null>(null);
  let feedback = $state<{ kind: "error" | "success"; message: string } | null>(null);
  let statusSeen = $state(false);
  let readingDevice = $state(false);
  let deletionDialog: HTMLDialogElement;
  let confirmDelete = $state(false);

  const phaseNames: Record<string, string> = {
    idle: "待機中",
    waiting: "待機中",
    connecting: "接続中",
    downloading: "ダウンロード中",
    uploading: "アップロード中",
    deleting: "削除対象を確認中",
    retrying: "再試行を待機中",
    complete: "同期完了",
    error: "同期エラー",
  };

  const isDirty = $derived(
    current !== null &&
      (form.root !== current.root ||
        form.layout !== current.layout ||
        form.coordinator_url !== current.coordinator_url ||
        form.auto_sync !== current.auto_sync ||
        form.autostart !== current.autostart ||
        form.mobile_data !== current.mobile_data ||
        form.retention_days !== current.retention_days ||
        form.delete_after_upload !== current.delete_after_upload ||
        coordinatorToken.trim() !== ""),
  );

  function errorMessage(cause: unknown): string {
    if (cause instanceof Error) return cause.message;
    if (typeof cause === "string") return cause;
    return "処理に失敗しました。時間をおいて再試行してください。";
  }

  async function refreshSettings(replaceDraft: boolean): Promise<void> {
    const settings = await invoke<Settings>("get_settings");
    current = settings;
    confirmDelete = false;
    if (replaceDraft) {
      const { root, layout, coordinator_url, auto_sync, autostart, mobile_data, retention_days, delete_after_upload } = settings;
      form = { root, layout, coordinator_url, auto_sync, autostart, mobile_data, retention_days, delete_after_upload };
    } else {
      form.delete_after_upload = settings.delete_after_upload;
    }
  }

  function changeDeleteSetting(event: Event): void {
    const toggle = event.currentTarget as HTMLInputElement;
    confirmDelete = false;
    if (!toggle.checked || current?.delete_after_upload) {
      form.delete_after_upload = toggle.checked;
      return;
    }
    toggle.checked = false;
    deletionDialog.showModal();
  }

  function confirmDeletion(): void {
    confirmDelete = true;
    form.delete_after_upload = true;
    deletionDialog.close();
  }

  function cancelDeletion(event?: Event): void {
    event?.preventDefault();
    confirmDelete = false;
    form.delete_after_upload = false;
    deletionDialog.close();
  }

  function invalidateDeletionConfirmation(): void {
    if (!confirmDelete) return;
    confirmDelete = false;
    form.delete_after_upload = false;
  }

  onMount(() => {
    let unlisten: UnlistenFn | undefined;
    let closed = false;
    void (async () => {
      try {
        const removeListener = await listen<SyncStatus>("sync-status", ({ payload }) => {
          status = payload;
          statusSeen = true;
        });
        if (closed) {
          removeListener();
          return;
        }
        unlisten = removeListener;
        const [initialStatus] = await Promise.all([
          invoke<SyncStatus>("get_status"),
          refreshSettings(true),
        ]);
        if (!statusSeen) status = initialStatus;
        statusSeen = true;
      } catch (cause) {
        feedback = { kind: "error", message: errorMessage(cause) };
      }
    })();
    return () => {
      closed = true;
      unlisten?.();
    };
  });

  async function save(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    if (action || readingDevice || !isDirty) return;
    const retention = form.retention_days;
    if (retention === undefined || !Number.isInteger(retention) || retention < 0 || retention > 3650) {
      feedback = { kind: "error", message: "ローカルコピーの保持日数は 0〜3650 の整数で指定してください。" };
      return;
    }
    const enablingDeletion = form.delete_after_upload && !current?.delete_after_upload;
    if (enablingDeletion && !confirmDelete) return;
    action = "save";
    feedback = null;
    try {
      const token = coordinatorToken.trim();
      await invoke("save_settings", {
        settings: {
          ...form,
          root: form.root.trim(),
          layout: form.layout.trim(),
          coordinator_url: form.coordinator_url.trim(),
          coordinator_token: token || undefined,
          retention_days: retention,
          confirm_delete: enablingDeletion && confirmDelete,
        },
      });
      coordinatorToken = "";
      await refreshSettings(true);
      feedback = { kind: "success", message: "設定を保存しました。" };
    } catch (cause) {
      feedback = { kind: "error", message: errorMessage(cause) };
    } finally {
      action = null;
    }
  }

  async function google(): Promise<void> {
    if (action || readingDevice || !current || (!current.oauth_configured && !current.drive_connected)) return;
    const connected = current.drive_connected;
    action = "oauth";
    feedback = null;
    try {
      await invoke(connected ? "disconnect_google" : "connect_google");
      await refreshSettings(false);
      feedback = {
        kind: "success",
        message: connected ? "Google アカウントとの接続を解除しました。" : "Google アカウントに接続しました。",
      };
    } catch (cause) {
      feedback = { kind: "error", message: errorMessage(cause) };
    } finally {
      action = null;
    }
  }

  async function syncNow(): Promise<void> {
    if (action || status.busy || readingDevice || !statusSeen) return;
    action = "sync";
    feedback = null;
    try {
      await invoke("sync_now");
    } catch (cause) {
      feedback = { kind: "error", message: errorMessage(cause) };
    } finally {
      action = null;
    }
  }
</script>

<main>
  <header class="title">
    <img src={mark} alt="" width="42" height="42" />
    <h1>HiDock Sync</h1>
  </header>

  <section class="status-panel" aria-label="同期状態">
    <div class="status-details" aria-live="polite">
      <div class="state">
        <span class="state-dot" class:error-dot={status.phase === "error"} class:active-dot={status.busy} class:ready-dot={status.connected || status.phase === "complete"}></span>
        <span>{statusSeen ? (phaseNames[status.phase] ?? "同期状態") : "状態を確認中"}</span>
      </div>
      <p class="status-message">{status.message}</p>
      <p class="device-state">
        {!statusSeen ? "P1 の接続を確認中" : status.connected ? "P1 接続済み" : "P1 未接続"}
        {#if status.pending > 0}
          <span aria-hidden="true">·</span> アップロード待ち {status.pending} 件
        {/if}
      </p>
    </div>
    <button class="primary sync-button" type="button" disabled={!statusSeen || status.busy || readingDevice || action !== null} onclick={syncNow}>
      {status.busy || action === "sync" ? "同期中…" : "今すぐ同期"}
    </button>
  </section>

  {#if feedback}
    <div class="feedback" class:failure={feedback.kind === "error"} role={feedback.kind === "error" ? "alert" : "status"}>
      {feedback.message}
    </div>
  {/if}

  <div class="scroll-area">
    <DevicePanel connected={status.connected} blocked={status.busy || action !== null} bind:reading={readingDevice} />

    <div class="card account-row">
      <div>
        <h2>Google Drive</h2>
        <p class="hint">
          {#if !current}
            状態を確認しています。
          {:else if current.drive_connected}
            Google アカウントに接続済み
          {:else if !current.oauth_configured}
            接続するには OAuth クライアントの設定が必要です。
          {:else}
            未接続
          {/if}
        </p>
      </div>
      <button class="secondary" type="button" disabled={(!current?.oauth_configured && !current?.drive_connected) || action !== null || status.busy || readingDevice} onclick={google}>
        {action === "oauth" ? (current?.drive_connected ? "解除中…" : "認可を待機中…") : (current?.drive_connected ? "接続を解除" : "Google に接続")}
      </button>
    </div>

    <form id="sync-settings" onsubmit={save}>
      <fieldset disabled={!current || action !== null || status.busy} class="settings-fields">
        <section class="card" aria-labelledby="placement-heading">
          <h2 id="placement-heading">Drive の保存先</h2>
          <div class="grid">
            <label>
              ルートフォルダ名
              <input type="text" bind:value={form.root} oninput={invalidateDeletionConfirmation} required maxlength="255" />
            </label>
            <label>
              フォルダ階層
              <input type="text" bind:value={form.layout} oninput={invalidateDeletionConfirmation} autocomplete="off" spellcheck="false" placeholder="YYYY/YYYY-MM-DD" aria-describedby="layout-hint" />
            </label>
          </div>
          <p class="hint" id="layout-hint">YYYY は年、MM は月、DD は日を表します。</p>
        </section>

        <details class="card coordinator" open={!current?.has_coordinator_token}>
          <summary>共有 ID サーバー</summary>
          <div class="coordinator-fields">
            <label>
              サーバー URL
              <input type="url" bind:value={form.coordinator_url} oninput={invalidateDeletionConfirmation} placeholder="https://sync.example.com" autocomplete="off" spellcheck="false" />
            </label>
            <label>
              共有トークン
              <input
                type="password"
                bind:value={coordinatorToken}
                oninput={invalidateDeletionConfirmation}
                autocomplete="new-password"
                spellcheck="false"
                placeholder={current?.has_coordinator_token ? "登録済み · 変更する場合のみ入力" : "共有トークンを入力"}
              />
            </label>
          </div>
        </details>

        <section class="card preferences" aria-labelledby="preferences-heading">
          <h2 id="preferences-heading">起動と同期</h2>
          <label class="toggle-row">
            <span>P1 接続時に自動で同期</span>
            <input type="checkbox" role="switch" bind:checked={form.auto_sync} />
          </label>
          {#if current?.platform === "android"}
            <label class="toggle-row">
              <span>従量制回線でのアップロードを許可</span>
              <input type="checkbox" role="switch" bind:checked={form.mobile_data} />
            </label>
          {:else}
            <label class="toggle-row">
              <span>Mac へのログイン時に起動</span>
              <input type="checkbox" role="switch" bind:checked={form.autostart} />
            </label>
          {/if}
        </section>

        <section class="card preferences" aria-labelledby="retention-heading">
          <h2 id="retention-heading">録音の保持</h2>
          <label class="retention-days">
            ローカルコピーの保持日数
            <input type="number" min="0" max="3650" step="1" inputmode="numeric"
              bind:value={form.retention_days} required aria-describedby="retention-hint" />
          </label>
          <p class="hint" id="retention-hint">0 は保持期限なし。音声とメタデータの Drive 保存が完了した、このアプリ内のコピーに適用されます。</p>
          <label class="toggle-row">
            <span>アップロード後に P1 本体から削除</span>
            <input type="checkbox" role="switch" checked={form.delete_after_upload}
              onchange={changeDeleteSetting} aria-describedby="device-deletion-hint" />
          </label>
          <p class="hint" id="device-deletion-hint">Google Drive 上の音声と本体の録音を照合できたものが対象です。</p>
        </section>
      </fieldset>

    </form>
  </div>

  <footer>
    <button class="primary" type="submit" form="sync-settings" disabled={!isDirty || action !== null || status.busy || readingDevice}>
      {action === "save" ? "保存中…" : "設定を保存"}
    </button>
  </footer>
</main>

<dialog bind:this={deletionDialog} oncancel={cancelDeletion} aria-labelledby="deletion-title" class="card deletion-dialog">
  <h2 id="deletion-title">P1 本体からの削除を有効にしますか？</h2>
  <p>設定の保存後、同期時に Drive 上の音声と本体録音の MD5 が一致したものを P1 本体から削除します。すでに Drive に保存済みの録音も対象です。削除後の本体録音は元に戻せません。</p>
  <div class="deletion-actions">
    <button class="secondary" type="button" onclick={() => cancelDeletion()}>キャンセル</button>
    <button class="primary" type="button" onclick={confirmDeletion}>有効にする</button>
  </div>
</dialog>

<style>
  .retention-days { display: block; max-width: 14rem; margin-top: 9px; }
  #retention-hint { margin-bottom: 8px; }
  .deletion-dialog { width: min(420px, calc(100% - 36px)); color: var(--text); }
  .deletion-dialog::backdrop { background: #101b16a8; }
  .deletion-dialog p { margin-top: 10px; }
  .deletion-actions { display: flex; flex-wrap: wrap; justify-content: flex-end; gap: 8px; margin-top: 14px; }
</style>
