# Phase 3 · macOS メニューバーアプリ

HiDock Sync は Tauri 2 と Svelte + TypeScript で構成する。設定と同期状態を小さなフォームで扱えるため Svelte を採用した。P1 の USB 取り込みと録音の保存には CLI と同じ Rust 実装を使う。ウィンドウを閉じてもメニューバーから同期を実行できる。

## セットアップ

1. [Phase 2 の手順](phase2-drive.md)に従い、共有 ID サーバーを用意する。Mac と Android で重複防止を共有する場合は、両端末が同じ永続 DB のサーバーを参照する。
2. Google Cloud で Drive API を有効にし、デスクトップ アプリ用 OAuth クライアントの JSON を取得する。既定のアプリデータディレクトリに `google-client.json` として置く。macOS の既定は `~/Library/Application Support/dev.hidock.sync/`。起動時に `HIDOCK_GOOGLE_CLIENT_JSON` で別ファイルを指定することもできる。
3. HiDock Sync を起動し、メニューバーのアイコンから「設定…」を開く。「Google に接続」を選び、システムブラウザーで `drive.file` の認可を完了する。
4. 設定で共有 ID サーバーの URL、トークン、Drive の保存先を入力する。「P1 接続時に自動で同期」を有効にして設定を保存する。ログイン時に起動したい場合は同じ画面で切り替える。

設定に入力した共有サーバーのトークンと Google のリフレッシュトークンは macOS Keychain に保存する。「接続を解除」は、この Mac の Google 認可情報を Keychain から削除する。ローカルの保留キューには初回接続した Drive アカウントと共有 ID サーバーの組み合わせが記録される。別の組み合わせで使う場合は別のデータディレクトリを選ぶ。

## 接続と再試行

アプリは起動時の USB 一覧と、nusb の接続・切断イベントから対象を検出する。接続後に一度 USB を読み取り、認識直後の一時エラーには間隔を空けて再試行する。「今すぐ同期」は自動同期の設定にかかわらず、接続中の P1 の読み取りとキューの送信を試みる。ネットワークの失敗で残ったキューは、SQLite の再試行時刻に従って送信する。トレイの状態欄と設定ウィンドウで進捗を確認できる。

完了や USB エラーは Tauri の通知プラグイン経由で macOS に通知する。通知の表示方法は macOS の「システム設定」→「通知」に従う。接続エラーでは、HiNotes のアプリや接続中のブラウザータブを先に切断する。

## 開発用ビルド

ワークスペースのルートで次を実行する。配布用署名・公証には別途 macOS の署名設定を用意する。

```sh
npm ci
npm run check
npm run tauri -- build --debug --bundles app --ci
```

[メニューバー](https://v2.tauri.app/learn/system-tray/) · [Autostart](https://v2.tauri.app/plugin/autostart/) · [Notifications](https://v2.tauri.app/plugin/notification/) · [デスクトップ OAuth](https://developers.google.com/identity/protocols/oauth2/native-app)
