# HiDock P1 USB プロトコルと実装方針

調査日 2026-12-08（JST） · Phase 0

## コアの採用判断

**`crates/hidock-core` に P1 向けの読み取り用 Jensen を Rust で自前実装する。** USB は nusb 0.2 系を使う。フレーム処理とコマンドは USB から切り離し、タイムアウト付きの送受信を `Transport` trait に載せる。macOS の列挙と Android の fd 受け取りは接続アダプターに置き、どちらも同じセッション実装を使う。テストでは、応答を任意の読み取り境界で返せるモックを使う。

| 参照 | ライセンス確認と評価 |
| --- | --- |
| pinhole-io/highdock-rs | 調査時の `0.1.0` は Cargo.toml で MIT を宣言。一般的な別名を含め独立したライセンス本文は確認できなかった。nusb 0.2、公開 `Transport`、`Device::new`、一覧、ストリーム受信、録音名照会、モックを備え、構造は目的に近い。一方、標準の USB アダプターはデバイス列挙から開く実装で、Android の fd 用コンストラクタがない。音声・話者分離・ASR の依存が必須で、Rust 要件もマニフェストの 1.100 と README の 1.94 で異なる。通常の open で USB 構成 1 の選択を毎回試み、録音名照会は後述の `0x0012`。直接採用とフォークは見送る。[Cargo.toml](https://github.com/pinhole-io/highdock-rs/blob/f0d3b739262794ca160af4661b80739cbc2359f7/Cargo.toml) · [README](https://github.com/pinhole-io/highdock-rs/blob/f0d3b739262794ca160af4661b80739cbc2359f7/README.md) · [device.rs](https://github.com/pinhole-io/highdock-rs/blob/f0d3b739262794ca160af4661b80739cbc2359f7/src/device.rs) · [usb.rs](https://github.com/pinhole-io/highdock-rs/blob/f0d3b739262794ca160af4661b80739cbc2359f7/src/usb.rs) |
| thekb/hidock-python | MIT 本文を PyPI 0.1.0 の公開コミットで確認。Apple Silicon Mac・P1 `10d6:b00e`・FW 1.4.7 の検証報告があり、P1 に絞ったパケット仕様の主な根拠にする。ソースで接続、フレーム、一覧、転送、録音状態を確認。[PyPI 0.1.0](https://pypi.org/project/hidock-python/0.1.0/) · [LICENSE](https://github.com/thekb/hidock-python/blob/229b2e9629869baaadd2e9bc7593df0b297a651f/LICENSE) · [transport.py](https://github.com/thekb/hidock-python/blob/229b2e9629869baaadd2e9bc7593df0b297a651f/src/hidock/transport.py) · [protocol.py](https://github.com/thekb/hidock-python/blob/229b2e9629869baaadd2e9bc7593df0b297a651f/src/hidock/protocol.py) · [device.py](https://github.com/thekb/hidock-python/blob/229b2e9629869baaadd2e9bc7593df0b297a651f/src/hidock/device.py) |
| sgeraldes/hidock-next | アーカイブ化済み。旧デスクトップ実装と同じコミットの MIT 本文を確認。ID、フレームと一覧構造、旧式の録音名照会を照合した。P1 FW 1.4.5 の Mac 上の検証報告には、インターフェースのカーネルドライバー競合と、一覧から推定した長さが実音声の4倍になる例がある。[LICENSE](https://github.com/sgeraldes/hidock-next/blob/8f657a09/LICENSE) · [constants.py](https://github.com/sgeraldes/hidock-next/blob/8f657a09/apps/desktop/src/constants.py) · [hidock_device.py](https://github.com/sgeraldes/hidock-next/blob/8f657a09/apps/desktop/src/hidock_device.py) · [実機報告](https://github.com/sgeraldes/hidock-next/issues/24) |
| MikeMcElwee/hidock-android-sync | MIT 本文を確認。Galaxy Z Fold 3（Android 14）と P1 mini（FW 2.2.3、`3887:2041`）の報告。Termux 経由で `UsbManager` が開いた fd を libusb に渡す。USB 許可の再取得、再起動、HiNotes との競合を Android 実機試験に反映する。macOS で列挙されないという記述の対象はその mini 構成である。メーカーは mini FW 2.3.1 以降の Mac / Windows 対応を案内している。[公式接続仕様](https://www.hidock.com/products/hidock-p1-mini) · [README](https://github.com/MikeMcElwee/hidock-android-sync/blob/2c24068d90c8cc2bff6811b6fe7fb14a23fa6961/README.md) · [LICENSE](https://github.com/MikeMcElwee/hidock-android-sync/blob/2c24068d90c8cc2bff6811b6fe7fb14a23fa6961/LICENSE) · [fd を使う処理](https://github.com/MikeMcElwee/hidock-android-sync/blob/2c24068d90c8cc2bff6811b6fe7fb14a23fa6961/hidock_sync.py) |

ここでの調査は挙動の比較と仕様の記録まで。将来 MIT 実装のコードを移植する場合は対象の版を固定し、元の著作権表示とライセンス本文を同梱する。

## USB 接続

### macOS

- この Mac の I/O Registry で `HiDock_P1`、VID `0x10D6`、PID `0xB00E`、デバイスクラス `0x00`、構成 1 のインターフェース 0（クラス `0xFF`、サブクラス `0xF0`）を観測した。参照実装の通信路は bulk OUT `0x01` と bulk IN `0x82`。標準マスストレージ経由でなく、このベンダーインターフェースを使う。[P1 の USB 実装](https://github.com/thekb/hidock-python/blob/229b2e9629869baaadd2e9bc7593df0b297a651f/src/hidock/transport.py)
- `nusb::list_devices` → VID/PID で照合 → `DeviceInfo::open` → 構成と endpoint descriptor を確認 → `claim_interface(0)` → Bulk 型の endpoint を開く。ベンダークラスは macOS が自動で構成しないことがある。今回の接続では構成 1 と代替設定 0 が見えている。未構成なら descriptor から該当する `bConfigurationValue` を特定する。USB 標準の `set_configuration` が必要と判明したら、実機の構成を変更する前に確認を取る。構成済みの機器は再構成せず、USB リセットも行わない。常駐時の接続検知には nusb の `watch_devices` と起動時の列挙を使う。[nusb の macOS 実装メモ](https://github.com/kevinmehall/nusb/blob/main/src/lib.rs) · [nusb 0.2.9 API](https://docs.rs/nusb/latest/nusb/) · [Device API](https://docs.rs/nusb/latest/nusb/struct.Device.html)
- claim は排他的。拒否時は「HiNotes のアプリや接続中のブラウザータブなどで P1 を切断して再試行」と案内し、占有元が特定できない場合は OS 側のアクセス拒否と区別する。nusb のドライバー detach は Linux 限定。通常ユーザーで claim できるかは Phase 1 の最初に確認する。[nusb の claim と detach](https://docs.rs/nusb/latest/nusb/struct.Device.html#method.claim_interface) · [P1 の macOS 競合報告](https://github.com/sgeraldes/hidock-next/issues/24)

### Android

- Phase 4 は対象の **P1** を OTG 接続し、`UsbManager.deviceList`、VID/PID、許可、claim、読み取り応答を実機で確認するところから始める。メイン Activity の `USB_DEVICE_ATTACHED` と `device_filter.xml` はまず `4310:45070` に絞る。コールド起動、`onNewIntent`、起動済みでの列挙を同じ処理につなぐ。未許可時は `requestPermission`、許可後に `openDevice` する。[Android USB Host](https://developer.android.com/develop/connectivity/usb/host) · [Tauri 2 モバイルプラグイン](https://v2.tauri.app/develop/plugins/develop-mobile/)
- Kotlin が `UsbDeviceConnection.getFileDescriptor()` を取得し、接続が有効な間にネイティブ側で fd を複製する。複製分を Rust の `OwnedFd` にして `nusb::Device::from_fd` に渡す。Rust 側がインターフェースを一度だけ claim する。detach や終了では転送を止め、Rust のインターフェースと複製 fd、Kotlin 側の接続をそれぞれ解放する。fd は WebView に公開しない。[UsbDeviceConnection](https://developer.android.com/reference/android/hardware/usb/UsbDeviceConnection#getFileDescriptor()) · [nusb の from_fd](https://docs.rs/nusb/latest/nusb/struct.Device.html#method.from_fd)
- USB 転送は Activity から独立した通知付きの `connectedDevice` フォアグラウンドサービスが所有する。マニフェストに `FOREGROUND_SERVICE`、`FOREGROUND_SERVICE_CONNECTED_DEVICE` を宣言し、USB を許可した画面が表示されている間に起動する。Android 13 以降の通常通知は `POST_NOTIFICATIONS` を扱う。拒否されても FGS 起動に通知オブジェクトは必要。切断後の Drive 再試行はネットワーク制約付きの永続ジョブで扱い、モバイル回線設定も送信前に適用する。アップロードに `dataSync` FGS を使う場合は `FOREGROUND_SERVICE_DATA_SYNC` が必要。Android 15 以降をターゲットとすると、バックグラウンドの `dataSync` はアプリ全体で 24 時間あたり計 6 時間に制限される。再起動後は `hasPermission` を確認し、必要に応じて再接続・再許可を案内する。Doze、端末メーカーの電池制限、画面を閉じた場合と OS がプロセスを止めた場合を分けて検証する。[FGS 種別](https://developer.android.com/develop/background-work/services/fgs/service-types) · [起動制約](https://developer.android.com/develop/background-work/services/fgs/restrictions-bg-start) · [FGS 時間制限](https://developer.android.com/develop/background-work/services/fgs/timeout) · [通知権限](https://developer.android.com/develop/ui/views/notifications/notification-permission) · [WorkManager](https://developer.android.com/develop/background-work/background-tasks/persistent/getting-started/define-work) · [Doze](https://developer.android.com/training/monitoring-device-state/doze-standby)

## Jensen の読み取り仕様

Jensen は公開実装から確認したワイヤー形式。ヘッダーは 12 バイト。複数バイトの整数はビッグエンディアン。

| オフセット | 内容 |
| --- | --- |
| 0–1 | マジック `0x1234` |
| 2–3 | コマンド ID（u16） |
| 4–7 | セッション内の連番（u32）。P1 向け参照実装では 1 から加算し 0 を飛ばす |
| 8 | ボディ後のパディング長。送信時は 0 |
| 9–11 | ボディ長（u24） |
| 12– | ボディに続いて指定バイト数のパディング |

1 回の USB read と 1 フレームは対応しない。分割ヘッダー、同時に届く複数フレーム、応答中の非同期通知を扱い、コマンドと連番が合う応答を読む。本文や音声中のマジックを検索して境界を推定しない。受信サイズに上限を設け、プロトコル異常や転送失敗後はセッションを閉じてから再試行する。[P1 のフレーム実装](https://github.com/thekb/hidock-python/blob/229b2e9629869baaadd2e9bc7593df0b297a651f/src/hidock/protocol.py)

| ID | 用途 | P1 向け実装で確認した形式 |
| --- | --- | --- |
| `0x0001` | デバイス情報 | 要求は空。応答のバイト 1–3 が FW の3成分、バイト 4 以降が ASCII シリアル（末尾 NUL を除く）。 |
| `0x0006` / `0x0004` | 録音数 / 一覧 | いずれも空要求。`0x0006` は件数 u32。一覧先頭に `FF FF` + 件数 u32 がある形式では、その件数が一覧側の基準。エントリは版 u8 + 名前長 u24 + UTF-8 名（末尾 NUL あり得る）+ ファイル長 u32 + 6 バイトのメタデータ + 16 バイト署名。エントリは複数フレームをまたぎ得る。実装では件数・名前長・重複・末尾を検証し、録音の開始や終了でスナップショットが揃わない場合は再取得する。 |
| `0x0005` | 録音の転送 | 要求ボディは元ファイル名の UTF-8 バイト列。同じ ID・連番の応答ボディを順に追記し、一覧の厳密なファイル長で完了する。途中の空ボディ、長さ超過、タイムアウト、抜去は失敗とする。 |
| `0x001D` | P1 の録音状態 | 空要求。空応答は待機中。非空応答は種別 u8、名前長 u8、UTF-8 名、経過秒 u16、サンプル数 u8、同数のサンプルバイト。FW 1.4.7 の実機報告は空応答までで、録音中の形式は参照実装の模擬試験で確認されている。 |
| `0x0012` | 旧式の録音名照会 | 空要求。highdock-rs と hidock-next の旧実装は応答を名前として解釈する。後者は最後に録音した名前が返る可能性も記載している。P1 の録音中判定には `0x001D` を優先し、`0x0012` を同義のフォールバックにはしない。 |

`0x0015`（21、部分転送）を P1 向けとする旧調査記録がある。同じ Issue の後続コメントには FW 1.4.5 で `0x0005` が成功した報告があり、FW 1.4.7 の hidock-python も `0x0005` を使う。Phase 1 は `0x0005` を検証する。[旧調査と後続の実機報告](https://github.com/sgeraldes/hidock-next/issues/24)

[hidock-python のコマンドと転送](https://github.com/thekb/hidock-python/blob/229b2e9629869baaadd2e9bc7593df0b297a651f/src/hidock/device.py) · [hidock-next の録音名照会](https://github.com/sgeraldes/hidock-next/blob/8f657a09/apps/desktop/src/hidock_device.py#L2666)

### 録音中の扱いと整合性

- 一覧取得後、各ファイルの転送直前に `0x001D` を読み、録音中と判明した名前を除外する。状態照会が失敗するか、非空応答から有効な名前が取れない場合は取り込みを保留する。空サイズのエントリも保留する。初回の実機検証では、録音機の物理操作で録音中と停止後の状態を確認する。CLI は録音の開始・停止を指示しない。
- 一時ファイルに元バイト列をストリーム保存し、カタログのサイズとの一致を確認してから確定する。ローカルで SHA-256 と MD5 を計算する。16 バイト署名を MD5 と説明する別実装もあるが、hidock-python と highdock-rs は署名として保持している。実データとの比較を行うまでは用途不明の値として記録する。ローカルのハッシュは再照合に使い、Drive の `md5Checksum` は後続のアップロード検証に使う。[16 バイト値を MD5 とする実装](https://github.com/sahiruha/HiDock_extracter) · [P1 参照実装の注意](https://github.com/thekb/hidock-python#python) · [Drive File リソース](https://developers.google.com/workspace/drive/api/reference/rest/v3/files)
- FW 1.4.7 のサンプルでは MP3・48 kHz・モノラル・96 kbps の報告がある。FW 1.4.5 の別のサンプルには末尾トレーラーも報告されている。Phase 1 は元の `.hda` を保存し、`ffprobe -v error -show_streams -show_format -of json FILE` でコーデック、チャンネル数、取得できる長さを記録する。後続の同期では内容が MP3 と判定できた場合だけ `.mp3` を付け、元バイト列は保持する。録音名から取った時刻はレコーダーの現地時刻として保存し、ホストのタイムゾーンで暗黙変換しない。`Rec00` の例から通常録音と BlueCatch 通話の区別は推定しない。モード不明とチャンネル数の実測を別々に記録する。[P1 1.4.7 の検証報告](https://pypi.org/project/hidock-python/0.1.0/) · [P1 1.4.5 の検証報告](https://github.com/sgeraldes/hidock-next/issues/24) · [ffprobe 公式資料](https://ffmpeg.org/ffprobe.html)

## 後続フェーズに影響する公式仕様

- **Drive**。v3 の `drive.file` でアプリが作成した項目とユーザーがアプリに開いた項目を扱える。resumable upload は `Location` を保持し、再開問い合わせの `308` と `Range` から次のオフセットを決める。アプリ限定の `appProperties` で録音の元名と SHA-256 を照合する。属性はキーと値を合わせて UTF-8 で 124 バイト以内のため、長い名前用には名前のハッシュによる照合と JSON 側への元名記録を用意する。音声と JSON の完了状態を個別に持たせる。[スコープ](https://developers.google.com/workspace/drive/api/guides/api-specific-auth) · [アップロード](https://developers.google.com/workspace/drive/api/guides/manage-uploads) · [カスタム属性](https://developers.google.com/workspace/drive/api/guides/properties)
- **二重登録**。同じ Google Cloud プロジェクトに macOS 用と Android 用のクライアントを作る構成で、両クライアント間のファイル可視性と `appProperties` 検索を実アカウントで双方向に確認する。Drive の `files.generateIds` は同一 ID を使った再送に有効だが、検索してから別々の ID で作ると同時同期には競合が残る。Phase 2 で共有の原子的な ID 割り当てなどの調整方法を決め、同時開始とアップロード応答消失を試験する。[属性による検索](https://developers.google.com/workspace/drive/api/guides/search-files) · [事前生成 ID](https://developers.google.com/workspace/drive/api/guides/create-file)
- **OAuth**。macOS は Desktop クライアントを使用し、システムブラウザー、ループバック、PKCE S256、`state` を使う。リフレッシュトークンは Keychain。Android は Google Identity Services の `AuthorizationClient` を第一候補とする。Android クライアントのループバックと汎用のカスタム URI に依存しない。端末側では既承認の `drive.file` のトークンを取得し、ユーザー操作が必要なときはキューを保持して画面で再承認する案を検証する。Google が案内するリフレッシュトークン付きのオフラインアクセスはサーバー側のコード交換が前提。端末側で保存が必要なトークンは Android Keystore の鍵で暗号化し、期限切れと画面を閉じた後の再取得可否を Phase 4 で確認する。[デスクトップ OAuth](https://developers.google.com/identity/protocols/oauth2/native-app) · [Android の移行ガイド](https://developers.google.com/identity/protocols/oauth2/resources/loopback-migration) · [AuthorizationClient](https://developers.google.com/android/reference/com/google/android/gms/auth/api/identity/AuthorizationClient) · [Android Keystore](https://developer.android.com/privacy-and-security/keystore)
- **Tauri 2**。macOS は tray-icon 機能と公式 Autostart / Notifications プラグインを使う。UI は状態と設定が中心なので、画面とフォームを小さなコンポーネントで実装できる Svelte + TypeScript を第一候補とする。同期エンジンは Tauri から独立させ、将来用の `TranscriptionProvider` trait はアップロードが確定した録音を受け取る境界に置く。[System Tray](https://v2.tauri.app/learn/system-tray/) · [Autostart](https://v2.tauri.app/plugin/autostart/) · [Notifications](https://v2.tauri.app/plugin/notification/)

## Phase 0 の確認結果と Phase 1 の判定条件

この Mac（Apple Silicon、macOS 27.2.1）で USB 列挙と構成済みの P1 インターフェースを確認した。Google Chrome などのデバイスハンドルは見えたが、インターフェースを占有しているかは未確認。`ffprobe` 8.1.1 は起動できた。Rust ツールチェーンは現行 PATH と標準のユーザー配置に見つからなかった。インターフェースの claim、Jensen の送受信、実機ファームウェアの取得、音声の取得と再生確認、Android での通信は未実施。Phase 1 の CLI は読み取り専用とし、削除・設定変更・時計書き込み・フォーマット・ファームウェアのコマンドを実機で実行しない。将来の削除は既定 OFF とし、Drive の MD5 との一致を確認する分岐をモックで検証してから実機操作の許可を求める。

Phase 1 は通常ユーザーで `info` の応答が取れるかを最初に判定する。続けて待機中と録音中の状態を比較し、`list`、`download`、`download-all` を実機で検証する。完了条件は取得バイト数が一覧と一致すること、`ffprobe` が実機音声を認識してチャンネル数を記録できること、録音中のファイルが転送されないこと。通常ユーザーで claim できない場合は、OS による拒否と HiNotes などによる占有を切り分けてから、実行方式を決める。

## Phase 1 の実機で確認した形式

FW 1.4.7 の実録音1件は、`.hda` のまま取得すると Ogg コンテナの Opus、48 kHz、1チャンネルだった。既報の MP3 と同じファームウェアで異なる形式が出たため、拡張子やファームウェアだけで形式を決められない。録音モードは今回の検証からは確定していない。

同じ録音を単体と一括の2回で読み、両方がカタログの 1,459,380 バイトと一致し、SHA-256 と MD5 もそれぞれ一致した。このサンプルのカタログ内16バイト署名は実ファイルの MD5 と異なった。署名とコンテンツのハッシュは別々に記録する。

実機で `0x001D` の録音中応答を受け取り、録音中のファイルが一覧に現れないことを確認した。停止後に待機中へ戻り、ファイルが一覧に追加された。追加のテスト録音も Ogg/Opus、48 kHz、1チャンネルだった。

## Phase 2 で採用した Drive 同期方式

別クライアント間の重複防止には、共有 SQLite サービスで Drive の事前生成 ID を原子的に選ぶ方式を採用した。録音ごとに音声 ID・JSON ID・親フォルダを固定し、同じ ID の競合を照合する。音声と JSON の再開・確認・再試行はそれぞれ独立している。構成と操作は [Phase 2 の同期手順](phase2-drive.md) を参照。

## P1 本体パネル

macOS と Android は共通の読み取りスナップショットで、録音状態・経過時間、録音数、バッテリー、空き容量、ファームウェア、録音品質、自動録音と通知音の設定値を表示する。本体パネルを開いたときと「状態を更新」を押したときに取得する。同期が USB インターフェースを使用中の場合は、解放を待つ。機器から取得できなかった項目は未取得として表示し、切断後は前回の結果だと分かるように表示する。

録音品質、自動録音、通知音などには公開参照実装の書き込み例がある。P1 FW 1.4.7 での書き込みは参照実装では模擬試験まで。P1 本体へ録音ファイルを保存する開始・停止の USB コマンドは確認できていない。H1E 向けの録音トグルと P1 のライブ PCM ストリーミングは別の機能として扱う。[P1 設定の参照実装](https://github.com/thekb/hidock-python#recording-quality-settings-and-file-management) · [機種別コマンドの記録](https://github.com/sgeraldes/hidock-next-2/blob/74356cd053e2aa744e933cb18ab87ecb390c2f1a/docs/devices/protocol.md)

### アプリから変更できる本体設定

v0.3.3 の Mac・Android アプリでは、「P1 本体」で現在値を読み取ったあと、録音品質・自動録音・本体の通知音を1項目ずつ変更できる。対象は FW 1.4.7 の待機中の P1。本体に送る前に、変更する項目名と値を画面で確認する。同じ値なら書き込み命令を送らない。

録音品質は `0x001E`、自動録音と通知音は `0x000C`。通知音の変更では前の設定フィールドを変更なしの値にする。応答を受けたあと設定を読み戻して値を確認する。書き込み後の通信異常では、状態を読み直してから判断する。Android で権限がない場合は、状態の更新で許可を取得してから変更操作をやり直す。[P1 設定の参照実装](https://github.com/thekb/hidock-python/blob/229b2e9629869baaadd2e9bc7593df0b297a651f/src/hidock/device.py#L124)

### P1 本体に保存する録音の開始・停止

- HiDock の公式 P1 ガイドでは、Room Mode の本体録音を物理 HiDock キーで開始する。公式デスクトップアプリの Live Note は P1 と Mac マイクを録音ソースとして切り替えられる。[P1 クイックスタート](https://www.hidock.com/blogs/user-guide/hidock-p1-quick-start-guide) · [HiDock App のリリースノート](https://app.hidock.com/release-notes)
- HiDock Next 2.0 の公開調査では、コマンド33と34はライブ PCM の制御と転送。録音を切り替えるコマンド28の対応範囲は検証した H1E で示されている。P1 FW 1.4.7 で本体にファイルを残す開始・停止の証拠は見つかっていない。[機種別プロトコル](https://github.com/sgeraldes/hidock-next-2/blob/74356cd053e2aa744e933cb18ab87ecb390c2f1a/docs/devices/protocol.md) · [ライブ音声の公開調査](https://github.com/sgeraldes/hidock-next-2/blob/74356cd053e2aa744e933cb18ab87ecb390c2f1a/docs/performance/2026-09-22-hidock-realtime-research.md)
- 将来候補が見つかった場合は、同一 FW で録音状態 `0x001D` が開始時と停止時に変わり、停止後の本体カタログに新規ファイルが現れて読み取れることを確認する。開発中の機器操作は、明示許可がある場合に限る。
