# macOS 版の配布

配布対象は Apple Silicon Mac です。GitHub Actions の「macOS release」がリリースビルドで DMG を作り、アプリのアーキテクチャとコード署名、DMG の整合性を確認します。成果物の DMG と `SHA256SUMS` は GitHub Releases の下書きにも添付されます。

## インストール

[GitHub Releases](https://github.com/k02miu/hidock-sync/releases) から公開済みの DMG をダウンロードします。DMG を開き、HiDock Sync を「アプリケーション」にドラッグします。起動後はメニューバーのアイコンから設定を開き、[初期設定](../README.md#はじめに)を進めます。

チェックサムを確認するには、DMG と同じディレクトリに `SHA256SUMS` を置いて `shasum -a 256 -c SHA256SUMS` を実行します。

## メンテナー向け

`src-tauri/tauri.conf.json` のバージョンを含むコミットにタグを付けて push します。たとえばバージョンが `0.4.0` の場合、公開候補は `v0.4.0`、動作確認用は `v0.4.0-preview.1` です。ワークフローはタグが指すコミットからビルドします。Actions の画面から同じタグを選んで実行することもできます。

### 公開候補

Apple Developer の Developer ID Application 証明書と秘密鍵、および公証用の App Store Connect チーム API キーを用意します。[Tauri の証明書設定](https://v2.tauri.app/distribute/sign/macos/) · [Apple の配布ガイド](https://developer.apple.com/documentation/xcode/packaging-mac-software-for-distribution)

リポジトリの **Settings → Secrets and variables → Actions** に次の Secrets を登録します。

| 名前 | 値 |
| --- | --- |
| `APPLE_CERTIFICATE` | 証明書と秘密鍵を含む PKCS#12（`.p12`）の Base64 |
| `APPLE_CERTIFICATE_PASSWORD` | `.p12` の書き出し時に設定したパスワード |
| `APPLE_SIGNING_IDENTITY` | `Developer ID Application: … (TEAMID)` の完全な名前 |
| `APPLE_API_ISSUER` | App Store Connect のチーム API キーの Issuer ID |
| `APPLE_API_KEY` | 同じ API キーの Key ID |
| `APPLE_API_KEY_P8` | `.p8` ファイルのテキスト全体 |

`v0.4.0` のようなタグでは、Developer ID で署名してから DMG を Apple に公証申請します。承認後にチケットを DMG に添付し、検証してからチェックサムを生成します。GitHub の下書きで成果物を確認し、クリーンな Apple Silicon Mac でインストール・起動を試してから **Publish release** を選びます。下書きへの添付で一時的に失敗した場合は **Re-run failed jobs** で再試行できます。

### 動作確認用

`v0.4.0-preview.1` のようなタグでは、Apple の認証情報なしでアドホック署名済みの DMG を作成できます。Apple の公証がないため、ダウンロードした DMG のアプリは Gatekeeper によって起動が制限されることがあります。Actions の成果物とプレリリースの下書きはメンテナーの動作確認に使います。

Apple Silicon Mac で手元用の DMG を作る場合は、通常の開発用ツールチェーンで次を実行します。

```sh
npm ci
APPLE_SIGNING_IDENTITY=- npm run tauri -- build \
  --target aarch64-apple-darwin --bundles app,dmg --ci -- --locked
```

DMG は `target/aarch64-apple-darwin/release/bundle/dmg/` に生成されます。
