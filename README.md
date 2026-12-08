# HiDock Sync

HiDock P1 の録音を読み取り、元のバイト列と録音メタデータ JSON を Google Drive に保存するアプリです。macOS はメニューバー常駐、Android は USB-C OTG と通知付き転送に対応します。

## macOS 版のダウンロード

Apple Silicon Mac 向けの公開済み DMG は [GitHub Releases](https://github.com/k02miu/hidock-sync/releases) から取得できます。[インストールと配布手順](docs/macos-release.md)

## はじめに

1. **共有 ID サーバー**を起動します。別の端末からアクセスする場合は HTTPS で提供します。Mac と Android の両方で同じ URL、トークン、永続 SQLite データベースを使います。セットアップは [共有 ID サーバーの手順](docs/phase2-drive.md) を参照してください。
2. **Google Cloud** で Drive API を有効にし、OAuth 同意画面を設定します。アプリが要求する Drive スコープは `https://www.googleapis.com/auth/drive.file` です。外部向けの同意画面がテスト中の場合は、利用するアカウントをテストユーザーに登録します。
3. **同じ Google Cloud プロジェクト**に、macOS 用の「デスクトップ アプリ」と Android 用の「Android」クライアントを作成します。Android 用にはパッケージ `dev.hidock.sync` と、実際にインストールする APK の署名証明書 SHA-1 を登録します。証明書は `apksigner verify --print-certs APK` で確認できます。
4. **macOS** ではクライアント JSON を `~/Library/Application Support/dev.hidock.sync/google-client.json` に置きます。メニューバーから設定を開き、「Google に接続」を選び、システムブラウザーで認可します。OAuth リフレッシュトークンは Keychain に保存されます。[macOS の手順](docs/phase3-macos.md)
5. **Android** では「Google に接続」から Mac と同じ Google アカウントを選びます。P1 をデータ対応の USB-C OTG ケーブルで接続し、USB 許可を与えます。転送通知を表示する場合は通知も許可します。[Android の手順](docs/phase4-android.md)
6. 両アプリの設定で、共有 ID サーバーの URL とトークンを入力して保存します。既定の Drive フォルダは `HiDock P1/YYYY/YYYY-MM-DD/` です。接続時の自動同期と「今すぐ同期」を利用できます。

OAuth クライアント情報とトークンは、ソースディレクトリや配布ファイルに含めず、アプリの設定や指定ファイルから渡します。

## 録音とストレージ

| 設定 | 動作 |
| --- | --- |
| P1 接続時に自動同期 | 取り込み済みの録音を判別し、新しい録音をローカルに保存して Drive キューに登録する。 |
| ローカル音声の保持日数 | 既定の `0` は無期限。日数を設定すると、音声と JSON の保存が完了した日から数え、期限を過ぎたアプリ管理のローカル音声を整理する。再取得を避けるため、小さな照合用記録と同期履歴は保持する。Mac は起動・同期時と常駐中、Android は起動・同期時に整理する。 |
| アップロード後に P1 本体から削除 | **既定 OFF。** 設定をオンにするときに確認画面が出る。既に保存済みの録音も対象。Drive の音声と JSON を照合し、P1 から読み直した音声の SHA-256 と、Drive の `md5Checksum` に一致する録音だけを対象にする。録音中は削除を保留する。応答が不明な削除の試行は自動で再送しない。 |
| 従量制回線でのアップロード | Android のみ。既定 OFF で、許可されたネットワークが使えるまでキューに残す。 |
| Mac へのログイン時に起動 | macOS のみ。設定から有効にすると、メニューバーアプリがログイン時に起動する。 |

「P1 本体」の自動録音は通話録音の本体設定です。手動録音の開始・停止は P1 本体で行います。取り込んだ音声は変換せず、MP3 と判定できた場合だけ Drive の拡張子を `.mp3` にします。

## Android で同期が止まった場合

USB 許可は切断や再起動後に再確認されます。HiNotes が先に P1 を開いている場合は、HiNotes での接続や USB の既定設定を確認してください。画面を閉じても起動済みのフォアグラウンドサービスは動きますが、Doze やメーカー独自の電池制限でキューの再試行が遅れることがあります。OS またはユーザーがアプリを強制停止した後は、アプリを開いて同期し直してください。[Android の制約](docs/phase4-android.md#android-の制約)

## 開発と検証

```sh
npm ci
npm run check
npm run build
cargo test --locked --workspace
```

`hidock-cli` の基本操作は `cargo run --locked -p hidock-cli -- --help` で確認できます。[Drive 同期手順](docs/phase2-drive.md) には `upload` と `sync` の使用例があります。[P1 の USB プロトコルと参照実装のライセンス](docs/protocol.md)
