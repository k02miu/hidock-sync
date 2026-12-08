<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { tick, untrack } from "svelte";

  interface DeviceSnapshot {
    firmware: string;
    recording: "idle" | "active";
    recording_seconds: number | null;
    recording_kind: number | null;
    count: number | null;
    battery_percent: number | null;
    battery_state: string | null;
    storage_total_bytes: number | null;
    storage_free_bytes: number | null;
    quality: string | null;
    auto_record: boolean | null;
    notification: boolean | null;
  }

  type DeviceChange =
    | { setting: "quality"; value: "normal" | "high" }
    | { setting: "auto_record" | "notification"; value: boolean };

  const settingNames = {
    quality: "録音品質",
    auto_record: "自動録音",
    notification: "本体の通知音",
  } as const;

  let { connected, blocked, reading = $bindable(false) }: {
    connected: boolean;
    blocked: boolean;
    reading?: boolean;
  } = $props();

  let expanded = $state(false);
  let snapshot = $state<DeviceSnapshot | null>(null);
  let updatedAt = $state<Date | null>(null);
  let error = $state<string | null>(null);
  let stale = $state(false);
  let writing = $state(false);
  let pendingChange = $state<DeviceChange | null>(null);
  let cancelButton = $state<HTMLButtonElement | null>(null);
  let previousConnected = false;
  let connection = 0;
  let requestedConnection = -1;
  const editable = $derived(
    connected && !blocked && !reading && !stale
      && snapshot?.firmware === "1.4.7" && snapshot.recording === "idle",
  );

  $effect(() => {
    if (connected !== previousConnected) {
      previousConnected = connected;
      connection += 1;
      if (!connected) {
        stale = true;
        error = null;
      }
    }
    if (!expanded || !connected || blocked) pendingChange = null;
    if (expanded && connected && !blocked && !reading && requestedConnection !== connection) {
      untrack(() => void refresh());
    }
  });

  async function refresh(): Promise<void> {
    if (!connected || blocked || reading) return;
    const requestConnection = connection;
    requestedConnection = requestConnection;
    pendingChange = null;
    reading = true;
    error = null;
    try {
      await readSnapshot(requestConnection);
    } finally {
      reading = false;
    }
  }

  async function readSnapshot(requestConnection: number): Promise<void> {
    try {
      const data = await invoke<DeviceSnapshot>("get_device_status");
      if (connected && requestConnection === connection) {
        snapshot = data;
        updatedAt = new Date();
        stale = false;
      }
    } catch (cause) {
      if (connected && requestConnection === connection) {
        stale = true;
        error = errorMessage(cause, "P1 の状態を取得できませんでした。");
      }
    }
  }

  function errorMessage(cause: unknown, fallback: string): string {
    if (typeof cause === "string") return cause;
    return cause instanceof Error ? cause.message : fallback;
  }

  function alternative(data: DeviceSnapshot, setting: DeviceChange["setting"]): DeviceChange | null {
    if (setting === "quality") {
      if (data.quality === "normal") return { setting, value: "high" };
      if (data.quality === "high") return { setting, value: "normal" };
      return null;
    }
    const value = data[setting];
    return value == null ? null : { setting, value: !value };
  }

  async function requestChange(setting: DeviceChange["setting"]): Promise<void> {
    if (!expanded || !editable || !snapshot || pendingChange) return;
    pendingChange = alternative(snapshot, setting);
    await tick();
    cancelButton?.focus();
  }

  async function applyChange(): Promise<void> {
    if (!expanded || !editable || !snapshot || !pendingChange) return;
    const { setting, value } = pendingChange;
    pendingChange = null;
    const change = alternative(snapshot, setting);
    if (!change || change.value !== value) return;

    const requestConnection = connection;
    reading = true;
    writing = true;
    error = null;
    try {
      await invoke("set_device_setting", { change });
      writing = false;
      if (connected && requestConnection === connection) {
        await readSnapshot(requestConnection);
      }
    } catch (cause) {
      if (connected && requestConnection === connection) {
        stale = true;
        const detail = errorMessage(cause, "P1 への変更要求に失敗しました。");
        error = `${detail} 状態を更新して本体の設定を確認してください。`;
      }
    } finally {
      writing = false;
      reading = false;
    }
  }

  function newValue(change: DeviceChange): string {
    return change.setting === "quality" ? quality(change.value) : switchStatus(change.value);
  }

  const unavailable = "未取得";
  const numberFormat = new Intl.NumberFormat("ja-JP", { maximumFractionDigits: 1 });
  const dateFormat = new Intl.DateTimeFormat("ja-JP", { month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit", second: "2-digit" });
  const powerStates: Record<string, string> = {
    charging: "充電中",
    full: "充電完了",
    charged: "充電完了",
    discharging: "放電中",
  };

  function recordingLabel(data: DeviceSnapshot): string {
    if (data.recording === "idle") return "待機中";
    const mode = data.recording_kind === 1 ? "・ささやき" : "";
    return "録音中" + mode;
  }

  function elapsed(seconds: number): string {
    const hours = Math.floor(seconds / 3600);
    const minutes = Math.floor(seconds % 3600 / 60);
    const rest = String(seconds % 60).padStart(2, "0");
    return hours > 0 ? `${hours}:${String(minutes).padStart(2, "0")}:${rest}` : `${minutes}:${rest}`;
  }

  function battery(data: DeviceSnapshot): string {
    if (data.battery_percent == null) return unavailable;
    const state = data.battery_state && powerStates[data.battery_state];
    return `${data.battery_percent}%${state ? ` · ${state}` : ""}`;
  }

  function capacity(bytes: number): string {
    const mib = bytes / (1024 ** 2);
    return mib >= 1024 ? `${numberFormat.format(mib / 1024)} GiB` : `${numberFormat.format(mib)} MiB`;
  }

  function storage(data: DeviceSnapshot): string {
    if (data.storage_free_bytes == null) return unavailable;
    const free = capacity(data.storage_free_bytes);
    return data.storage_total_bytes == null ? free : `${free} / ${capacity(data.storage_total_bytes)}`;
  }

  function quality(value: string | null): string {
    if (value === "normal") return "標準";
    if (value === "high") return "高音質";
    return unavailable;
  }

  function switchStatus(value: boolean | null): string {
    return value == null ? unavailable : value ? "オン" : "オフ";
  }
</script>

<details class="card device-panel" bind:open={expanded}>
  <summary>
    P1 本体
    {#if snapshot}
      <span class="device-summary">{stale ? "前回 · " : ""}{recordingLabel(snapshot)}</span>
    {/if}
  </summary>
  <div class="device-panel-body">
    <div class="device-panel-actions">
      <p class="hint" aria-live="polite">
        {#if !connected}
          {snapshot ? "未接続 · 前回の取得結果" : "P1 を USB で接続してください。"}
        {:else if writing}
          本体の設定を変更中…
        {:else if reading}
          本体の状態を取得中…
        {:else if blocked}
          処理中 · 状態の更新は完了後に行えます
        {:else if updatedAt}
          {stale ? "前回の取得" : "最終取得"} <time datetime={updatedAt.toISOString()}>{dateFormat.format(updatedAt)}</time>
        {:else}
          本体の状態は未取得です
        {/if}
      </p>
      <button
        class="secondary"
        type="button"
        disabled={!connected || blocked || reading}
        onclick={refresh}
      >状態を更新</button>
    </div>
    {#if error}
      <p class="device-panel-error" role="alert">{error}</p>
    {/if}
    {#if snapshot}
      <dl class="device-facts">
        <div>
          <dt>録音状態</dt>
          <dd>
            {recordingLabel(snapshot)}
            {#if snapshot.recording === "active" && snapshot.recording_seconds != null}
              <span class="device-elapsed">{elapsed(snapshot.recording_seconds)}</span>
            {/if}
          </dd>
        </div>
        <div>
          <dt>バッテリー</dt>
          <dd>{battery(snapshot)}</dd>
        </div>
        <div>
          <dt>空き容量</dt>
          <dd>{storage(snapshot)}</dd>
        </div>
        <div>
          <dt>本体の録音件数</dt>
          <dd>{snapshot.count == null ? unavailable : `${snapshot.count} 件`}</dd>
        </div>
        <div>
          <dt>録音品質</dt>
          <dd>
            {quality(snapshot.quality)}
            {#if snapshot.firmware === "1.4.7" && alternative(snapshot, "quality")}
              <button class="secondary setting-edit" type="button" disabled={!editable || pendingChange !== null} onclick={() => requestChange("quality")}>録音品質を変更</button>
            {/if}
          </dd>
        </div>
        <div>
          <dt>自動録音</dt>
          <dd>
            {switchStatus(snapshot.auto_record)}
            {#if snapshot.firmware === "1.4.7" && alternative(snapshot, "auto_record")}
              <button class="secondary setting-edit" type="button" disabled={!editable || pendingChange !== null} onclick={() => requestChange("auto_record")}>自動録音を変更</button>
            {/if}
          </dd>
        </div>
        <div>
          <dt>本体の通知音</dt>
          <dd>
            {switchStatus(snapshot.notification)}
            {#if snapshot.firmware === "1.4.7" && alternative(snapshot, "notification")}
              <button class="secondary setting-edit" type="button" disabled={!editable || pendingChange !== null} onclick={() => requestChange("notification")}>通知音を変更</button>
            {/if}
          </dd>
        </div>
        <div>
          <dt>ファームウェア</dt>
          <dd>{snapshot.firmware || unavailable}</dd>
        </div>
      </dl>
    {/if}
    {#if pendingChange}
      <section class="setting-confirm" aria-label="P1 本体設定の変更確認">
        <p aria-live="polite">P1 本体の「{settingNames[pendingChange.setting]}」を「{newValue(pendingChange)}」に変更しますか？</p>
        <div>
          <button class="secondary" type="button" bind:this={cancelButton} onclick={() => { pendingChange = null; }}>キャンセル</button>
          <button class="primary" type="button" disabled={!editable} onclick={applyChange}>本体に反映</button>
        </div>
      </section>
    {/if}
  </div>
</details>

<style>
  .device-panel { margin-bottom: 10px; }
  .device-summary { margin-inline-start: 8px; color: var(--muted); font-size: 12px; font-weight: 500; }
  .device-panel-body { margin-top: 10px; }
  .device-panel-actions { display: flex; flex-wrap: wrap; gap: 8px 12px; align-items: center; justify-content: space-between; }
  .device-panel-actions p { margin-top: 0; }
  .device-panel-error { margin-top: 9px; color: var(--error); font-size: 12px; overflow-wrap: anywhere; }
  .device-facts { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 0 16px; margin: 9px 0 0; }
  .device-facts > div { padding-block: 7px; border-top: 1px solid var(--border); min-width: 0; }
  .device-facts dt { color: var(--muted); font-size: 12px; }
  .device-facts dd { margin: 2px 0 0; font-weight: 600; overflow-wrap: anywhere; }
  .device-elapsed { margin-inline-start: 5px; color: var(--muted); font-variant-numeric: tabular-nums; }
  .setting-edit { display: block; margin-top: 5px; padding-inline: 8px; font-size: 12px; }
  .setting-confirm { margin-top: 10px; padding: 10px; border: 1px solid var(--panel-border); border-radius: 8px; background: var(--panel); }
  .setting-confirm p { margin: 0 0 8px; }
  .setting-confirm > div { display: flex; flex-wrap: wrap; justify-content: flex-end; gap: 6px; }
</style>
