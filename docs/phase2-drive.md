# Phase 2 · Google Drive 同期

Mac と Android の同期クライアントは、同じ Google アカウント、同じ Google Cloud プロジェクトの OAuth クライアント、同じ共有 ID サーバーを使う。録音の識別には元ファイル名と SHA-256 を使用する。共有サーバーは、録音ごとに事前生成した音声と JSON の Drive ID および保存先フォルダ ID を SQLite に固定する。音声や Google OAuth トークンは Drive API に直接送る。

同時起動でも作成先の ID は同じになる。Drive が `409` を返すか完了応答が失われた場合は、その ID を読み直して録音の識別情報を照合する。音声はサイズ、MD5、取得できる場合は Drive が計算した SHA-256 も照合する。JSON は実際の内容とハッシュを確認し、予約済みの音声 ID とハッシュを参照していることを検証する。先に JSON を作成した端末は、その JSON に記録される。

音声と JSON はそれぞれの完了状態、再開 URL、次回試行時刻をローカル SQLite に保存する。音声を送れない場合も、予約済みの音声 ID を参照する JSON は送信できる。リトライでは成功済みの側を飛ばし、期限切れの再開 URL は同じ Drive ID で作り直す。

## CLI で動かす

Google Cloud プロジェクトで Drive API を有効にし、CLI 用のデスクトップ OAuth クライアントに `https://www.googleapis.com/auth/drive.file` を認可する。Android 用クライアントは同じプロジェクトに作成する。CLI の認証情報は環境変数で渡す。

| 環境変数 | 用途 |
| --- | --- |
| `HIDOCK_GOOGLE_ACCESS_TOKEN` | 既に発行した `drive.file` 用のアクセストークンで短時間の検証を行う |
| `HIDOCK_GOOGLE_CLIENT_ID`、`HIDOCK_GOOGLE_REFRESH_TOKEN`、必要なら `HIDOCK_GOOGLE_CLIENT_SECRET` | リフレッシュトークンでアクセストークンを更新する。アクセストークン変数を指定している場合は、その値を優先する |
| `HIDOCK_COORDINATOR_URL`、`HIDOCK_COORDINATOR_TOKEN` | 両クライアントが使う共有サーバーの URL と共通トークン |
| `HIDOCK_SYNC_DEVICE` | JSON に記録する同期端末名 |
| `HIDOCK_STATE_DIR` | ローカルキューと音声の作業領域。macOS の既定は `~/Library/Application Support/hidock-sync` |

ローカル検証では、作業用のシェルに32バイト以上のランダムな `HIDOCK_COORDINATOR_TOKEN` を設定する。同じトークンを CLI に設定し、サーバーを起動する。DB は永続領域のパスを選ぶ。

```sh
HIDOCK_COORDINATOR_DB=/absolute/private/path/allocations.sqlite3 \
  cargo run --locked -p hidock-coordinator
```

既定の URL は `http://127.0.0.1:7788`。別端末から使う場合は HTTPS のリバースプロキシを経由し、両端末を同じ SQLite DB を使うサーバーに向ける。録音の確定済み ID はこの DB に記録するため、継続利用するサーバーの DB はバックアップする。クライアントを別のアカウントやサーバーに切り替えるときは、それぞれのローカル状態ディレクトリを用意する。単一サーバーでの運用と HTTPS 経由の接続でこの構成を利用する。

```sh
export HIDOCK_COORDINATOR_URL=http://127.0.0.1:7788
cargo run --locked -p hidock-cli -- upload /path/to/original.hda
cargo run --locked -p hidock-cli -- sync --watch
```

- `upload` は Phase 1 の隣接 JSON（例 `original.hda.json`）を読み、元バイト列のサイズとハッシュを検証してからキューへ保存する。
- `sync` は USB の録音を取り込み、保存したキューも処理する。USB をつながず再試行するには `sync --skip-usb`、通信せず保存するには `--queue-only` を使う。`--retry-now` は現在の待機時間を一度スキップし、`--watch` はキューが空になるまで期限到来時に再試行する。
- `--root` と `--layout` の既定は `HiDock P1` と `YYYY/YYYY-MM-DD`。ファイル名から取り出した録音機の日時でフォルダとファイル名を作る。最初に予約されたフォルダを音声と JSON の両方に使う。
- 内容から MP3 を判定できた場合は Drive の拡張子を `.mp3` にする。Ogg/Opus を含むその他のバイト列は `.hda` として保存する。どちらの場合もエンコードや変換は行わない。

[Drive API のスコープ](https://developers.google.com/workspace/drive/api/guides/api-specific-auth) · [事前生成 ID](https://developers.google.com/workspace/drive/api/guides/create-file#use_pre-generated_ids_to_upload_files) · [再開可能なアップロード](https://developers.google.com/workspace/drive/api/guides/manage-uploads#resume-upload) · [複数 OAuth クライアント](https://developers.google.com/identity/protocols/oauth2/cross-client-identity)
