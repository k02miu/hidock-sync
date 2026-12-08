# Phase 4 · Android の USB 同期

Android 7（API 24）以降の USB Host 対応端末で利用する。検証ビルドは arm64。Google Drive への接続には Google Play 開発者サービスが必要。

## ビルド

ワークスペースのルートで Android SDK 36、NDK、JDK、Rust の Android ターゲットを用意する。Tauri が生成した Gradle プロジェクトは `src-tauri/gen/android` にある。

```sh
npm ci
rustup target add aarch64-linux-android
npm run tauri -- android build --debug --target aarch64 --apk --ci
```

デバッグ署名を固定する場合は、既存のデバッグキーストアのパスを `HIDOCK_ANDROID_DEBUG_KEYSTORE` で指定できる。配布用署名は Android OAuth 登録時に使う証明書と合わせる。

### 16 KBページサイズ

Android のネイティブライブラリは NDK r27 のリンク時に16 KB境界を指定する。APK の確認では、外側の ZIP 配置と `.so` 内部の ELF の両方を検査する。APK に含まれるすべての `.so` について、`llvm-readelf -lW` の `LOAD` のアラインメントが `0x4000` 以上であることを確認する。そのうえで Android Build Tools の `zipalign -c -P 16 -v 4 <APK>` と `apksigner verify <APK>` を実行する。[Android 公式の16 KB対応手順](https://developer.android.com/guide/practices/page-sizes)

## Google Drive と共有予約

1. Drive API を有効にした、Mac と同じ Google Cloud プロジェクトを使う。Android 用 OAuth クライアントにパッケージ名 `dev.hidock.sync` と APK の署名証明書 SHA-1 を登録する。デバッグ・配布ビルドにはそれぞれ実際に使用する証明書を登録する。
2. HiDock Sync の「Google に接続」で Mac と同じ Google アカウントを選ぶ。Google Identity Services の `AuthorizationClient` は `drive.file` だけを要求する。保存する Google 認可情報と共有サーバートークンは Android Keystore の鍵で暗号化する。
3. [Phase 2 の手順](phase2-drive.md)に従って、Mac と同じ共有 ID サーバーを指定する。端末間では HTTPS でアクセスできる1つのサーバーと永続 DB を使う。
4. 「P1 接続時に自動で同期」を有効にして、USB データ対応ケーブルで P1 を接続し、システムの USB 権限を許可する。従量制回線でアップロードする場合は設定で許可する。既定では Wi‑Fi など非従量制回線が使えるまでローカルキューに残る。

## Android の制約

- 接続方式は端末の USB Host（OTG）に依存する。Android に USB デバイスとして見えない場合は、OTG 対応ケーブルや端末の USB 設定を確認する。アプリが開いている場合は「今すぐ同期」で接続済みデバイスを再確認できる。
- Android の USB 権限は通常、切断すると失効する。再起動後や端末を抜き差しした後は `UsbManager.hasPermission` を確認し、必要に応じてシステムの許可画面を表示する。既定の USB ハンドラーとして HiNotes が選ばれている場合は、HiNotes の既定をクリアして再接続する。
- USB 転送は通知付きの `connectedDevice` フォアグラウンドサービスで動かし、Drive 送信中は用途に応じた `dataSync` を使う。Android 13 以降では、通知欄への表示に通知の許可が必要。画面操作で Activity を閉じてもサービスは継続する。OS またはユーザーがアプリを強制停止した場合は、次の起動と再許可が必要になることがある。
- 再送時刻は SQLite に残り、USB を抜いた後の送信は OS の永続ジョブに登録する。Doze、バッテリーセーバー、メーカー独自制限では実行が遅延することがある。Android 15 以降ではバックグラウンドの `dataSync` フォアグラウンドサービスに実行時間制限がある。
- Google Play 開発者サービスが端末上の認可を更新できない場合はキューを保持し、設定画面で再接続する。協調サーバー、OAuth クライアント、Drive アカウントの組み合わせを揃えると、両端末は同じ録音の予約済み Drive ID を参照できる。

[Android USB Host](https://developer.android.com/develop/connectivity/usb/host) · [フォアグラウンドサービスの種別](https://developer.android.com/develop/background-work/services/fgs/service-types) · [実行時間制限](https://developer.android.com/develop/background-work/services/fgs/timeout) · [Doze と App Standby](https://developer.android.com/training/monitoring-device-state/doze-standby) · [Google 認可](https://developer.android.com/identity/authorization) · [Android Keystore](https://developer.android.com/privacy-and-security/keystore)
