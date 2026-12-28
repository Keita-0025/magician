# Magician

Instagram DM で投稿・リールを共有するだけで、AI（Gemini API）が材料・分量・手順を自動で整理・再現し、スマホで体感 0ms で料理できるレシピアプリです。

## アーキテクチャ

| レイヤー | 技術スタック | 月額 0 円クラウド構成 | 将来の AWS 移行先 |
| --- | --- | --- | --- |
| Frontend | Svelte 5 SPA (Vite + TypeScript + PWA + IndexedDB) | Cloudflare Pages | S3 + CloudFront |
| Backend | Rust (Axum + Tokio + sqlx) | Google Cloud Run (`min-instances=0`) | ECS / App Runner / Lambda |
| Database | PostgreSQL (`migrations/`) | Neon Postgres | Amazon RDS / Aurora PostgreSQL |
| Async Job | `JobDispatcher` trait（MVP はインプロセス `tokio::spawn`） | Cloud Run インプロセス | Amazon SQS + Worker |
| AI | Gemini API (Flash 系・構造化 JSON 出力) | Google AI Studio Free / Pay-as-you-go | そのまま（または Amazon Bedrock） |
| Bot | Meta Instagram Messaging API Webhook | Meta App (開発モード / テスター) | そのまま |

### 設計の要点

- **二段 AI レシピ化パイプライン**: キャプション／テキストがある場合は即座に Gemini Flash で仮レシピを生成・保存（`enriching` / `ready`）し、動画／画像メディアがある場合はバックグラウンドで詳細補完して `ready` に更新します。
- **Meta 規約・著作権配慮**: Webhook 経由の一時 CDN 動画・画像はメモリ上で解析後ただちに破棄し、元メディア自体はサーバーや DB に永久保存しません（`AUTO_COVER_THUMBNAIL=true` 既定時は完成カットの軽量 JPEG サムネイル1フレームのみを `cover_image` へ自動抽出し、`false` で無効化できます）。キャプションの丸コピーを行わず調理手順として再構成し、出典情報（`source_url` / `source_author`）と AI 再現フラグ（`is_generated_recipe`）を保持します。
- **体感 0ms モバイル調理 UI**: IndexedDB にレシピ一覧・買い物チェック・調理ステップ完了状態を保存して即時描画し、裏で `updated_since` 差分同期を実行します。人数切替（0.5人前刻み）や検索・タグ絞り込みはクライアント側で即座に反映され、Screen Wake Lock API で調理中の画面消灯も防止できます。
- **マルチユーザー前提のデータ分離**: 全レシピに `owner_id` カラムを持ち、`X-Owner-Id` ヘッダ（未指定時は `DEFAULT_OWNER_ID`）でクエリを分離しています。

## ディレクトリ構成

```text
.
├── backend/                  # Rust (Axum + Tokio + sqlx) API サーバー & Dockerfile
├── frontend/                 # Svelte 5 SPA + Vite + PWA
├── migrations/               # PostgreSQL マイグレーション SQL
├── scripts/                  # GCP Secret Manager ローテーションスクリプト
├── docker-compose.yml        # ローカル開発用 Postgres + Backend
├── .env.example              # 環境変数テンプレート（機密値は入れない）
└── .github/workflows/
    ├── ci.yml                # Rust & Svelte 5 CI
    └── deploy.yml            # Cloud Run / Cloudflare Pages 最小 CD
```

---

## ローカル起動手順

### 1. 環境変数の準備

```sh
cp .env.example .env
```

`.env` に `GEMINI_API_KEY`（Google AI Studio で発行）などを設定してください。`.env` は `.gitignore` 済みです。

### 2. PostgreSQL と Rust バックエンドの起動

#### 方法 A: Docker Compose でまとめて起動

```sh
docker compose up --build
```

#### 方法 B: PostgreSQL のみ Docker で起動し、Rust を手元で起動

```sh
docker compose up -d postgres
cd backend
export DATABASE_URL="postgres://magician:magician@localhost:5432/magician"
export GEMINI_API_KEY="your-gemini-api-key"
export INSTAGRAM_VERIFY_TOKEN="change-me-verify-token"
export INSTAGRAM_APP_SECRET="change-me-app-secret"
cargo run
```

起動すると起動時に `migrations/` が自動適用され、`http://localhost:8080/healthz` が `{"status":"ok"}` を返します。

### 3. Svelte 5 フロントエンドの起動

```sh
cd frontend
npm install
VITE_API_BASE_URL=http://localhost:8080 npm run dev
```

ブラウザで `http://localhost:5173` を開きます。バックエンド未起動時でも「オフラインデモ表示」で検索・人数換算・買い物チェック・手動追加 UI を試せます。

### 4. 主要 API エンドポイント

| Method | Path | 用途 |
| --- | --- | --- |
| `GET` | `/healthz` | ヘルスチェック |
| `GET` | `/api/auth/status` | 認証要否・現在のセッション有効状態の確認（公開エンドポイント） |
| `POST` | `/api/auth/login` | パスコード検証とサーバー署名済みセッショントークン（有効期限30日）の発行 |
| `GET` | `/api/webhook/instagram` | Meta Webhook 検証チャレンジ |
| `POST` | `/api/webhook/instagram` | Instagram DM Webhook 受信（`X-Hub-Signature-256` 検証後に即時 `200 OK`） |
| `GET` | `/api/recipes` | 一覧取得（`q`, `tag`, `updated_since`, `favorite`、ヘッダ `X-Owner-Id`） |
| `GET` | `/api/recipes/{id}` | レシピ詳細取得 |
| `POST` | `/api/recipes/ingest` | Web UI からの手動投入（テキスト・URL・base64 画像） |
| `PATCH` | `/api/recipes/{id}` | タイトル・材料・手順・タグ・お気に入り・メモの更新 |
| `DELETE` | `/api/recipes/{id}` | レシピ削除 |

---

## Instagram Bot 設定ガイド

個人利用 MVP では **Meta 開発モード（Development Mode）＋ Instagram Tester** を使うことで、アプリ審査なしで自分の Instagram アカウントから DM 共有テストが可能です。

1. **Bot 用 Instagram アカウントをプロアカウントへ切替**
   - Bot 専用の Instagram アカウントを用意し、設定 → アカウントの種類とツール → **プロアカウントに切り替える**（クリエイターまたはビジネス）を選択します。
   - 必要に応じて Facebook ページとリンクします。
2. **Meta App 作成（開発モードのまま）**
   - [Meta for Developers](https://developers.facebook.com/) でアプリを作成し、**Instagram（Instagram API with Instagram Login / Messaging）** を追加します。
   - アプリは **開発モード（Development）** のままで運用します。
3. **Instagram Tester の登録と承認**
   - Meta App Dashboard → **アプリの役割（App Roles）→ 役割** で、自分の普段使いの Instagram アカウントを **Instagram Tester** として追加します。
   - 普段使いの Instagram アカウント側で「設定 → アプリとウェブサイト → テスターの招待」を開き、招待を承認します。
4. **Webhook URL の設定**
   - 公開 HTTPS URL（デプロイ済み Cloud Run URL、またはローカル検証時は Cloudflare Tunnel / ngrok 等）を用意します。
   - Webhook 設定に以下を登録します：
     - **Callback URL**: `https://<your-backend-host>/api/webhook/instagram`
     - **Verify Token**: バックエンドの `INSTAGRAM_VERIFY_TOKEN` と同じ文字列
     - **購読フィールド（Webhook Fields）**: `messages`
   - Meta App の **App Secret** をバックエンドの `INSTAGRAM_APP_SECRET` に設定します（`X-Hub-Signature-256` の HMAC-SHA256 署名検証に使用）。
5. **初回メッセージリクエスト承認の注意点**
   - 普段使いアカウントから Bot アカウントへ初めて DM（投稿・リールの共有やテキスト）を送ると、Instagram の仕様上 **「メッセージリクエスト」** に入ることがあります。
   - 初回のみ、Bot 用アカウント側の Instagram アプリ（または Meta Business Suite）でそのメッセージリクエストを **承認（Accept）** してください。承認後は DM 共有がそのまま Webhook に届くようになります。
6. **解析完了の DM 返信（任意）**
   - `INSTAGRAM_ACCESS_TOKEN` と `APP_BASE_URL` を設定すると、レシピ化完了後に Bot が料理名と Web アプリ直リンク（`{APP_BASE_URL}/#/recipes/{id}`）を DM 返信します。未設定時は返信をスキップし、Web アプリ側だけで閲覧できます。
   - **Instagram API with Instagram Login** を使う場合は、`INSTAGRAM_GRAPH_API_BASE=https://graph.instagram.com/v21.0` を設定してください（Facebook Login / Messenger API の既定値は `https://graph.facebook.com/v21.0`）。

---

## 月額 0 円クラウドデプロイ手順

### 1. Database — Neon Postgres（無料枠）

1. [Neon](https://neon.tech/) でプロジェクトを作成し、接続文字列（`DATABASE_URL`、`sslmode=require` 付き）を取得します。

### 2. AI — Gemini API

1. [Google AI Studio](https://aistudio.google.com/) で `GEMINI_API_KEY` を発行します。
2. 使用モデルは既定で `gemini-3.5-flash-lite`（`GEMINI_MODEL` で変更可能）です。

### 3. Backend — Google Cloud Run（`min-instances=0`）

リポジトリルートからビルド＆デプロイします（`backend/Dockerfile` は `PORT` 環境変数に対応しています）。

```sh
gcloud run deploy magician-api \
  --source . \
  --dockerfile backend/Dockerfile \
  --region asia-northeast1 \
  --allow-unauthenticated \
  --min-instances 0 \
  --max-instances 3 \
  --memory 512Mi \
  --cpu 1 \
  --no-cpu-throttling \
  --set-env-vars "APP_BASE_URL=https://magician.pages.dev,ALLOWED_ORIGINS=https://magician.pages.dev,DEFAULT_OWNER_ID=default,INSTAGRAM_OWNER_ID=default,GEMINI_MODEL=gemini-3.5-flash-lite" \
  --set-secrets "DATABASE_URL=magician-db-url:latest,GEMINI_API_KEY=magician-gemini-key:latest,INSTAGRAM_VERIFY_TOKEN=magician-ig-verify:latest,INSTAGRAM_APP_SECRET=magician-ig-secret:latest,API_AUTH_TOKEN=magician-api-token:latest"
```

> **運用上の注意**:
> - **個人専用パスコード認証とシークレット非埋め込み**: Cloud Run を `--allow-unauthenticated` で公開する際は `API_AUTH_TOKEN` を設定し、`ALLOWED_ORIGINS` をフロントの本番オリジンに限定してください。フロントエンドの公開 JS バンドルには一切シークレットを埋め込まず、初回アクセス時にロック画面からパスコードを入力して `POST /api/auth/login` でサーバー署名済みセッショントークン（HMAC-SHA256・30日間有効）を取得し、`localStorage` に保持します。`API_AUTH_TOKEN` をローテーションすると発行済みの全セッショントークンが自動的に失効します。CLI / スクリプトからは従来どおり `Authorization: Bearer <API_AUTH_TOKEN>` も利用できます。
> - **レート制限（インプロセス・無料枠対応）**: `POST /api/auth/login` は IP ごとに 15 分間で 5 回失敗すると `429 Too Many Requests`（`Retry-After` 付き）でロックアウトします。`POST /api/recipes/ingest` は 10 分間に 20 リクエスト、その他の `/api/recipes*` は 1 分間に 120 リクエストまでに制限されます。
> - **バックグラウンド解析と CPU 割り当て**: MVP は Webhook (`200 OK`) / 手動投入 (`202 Accepted`) の返却後にインプロセスで Gemini 解析を完了させるため、`--no-cpu-throttling` と `--memory 512Mi`（メディア一時バッファ余裕分）を推奨しています。リクエスト外課金を完全にゼロへ抑えたい場合は、`JobDispatcher` trait を Cloud Tasks（将来は AWS SQS）へ差し替えて別 HTTP リクエスト内で解析する構成に移行できます。
> - `gcloud run deploy --source .` で Dockerfile パスを指定できない環境では、Cloud Build / `docker build -f backend/Dockerfile -t <IMAGE> .` で Artifact Registry へ push してから `--image <IMAGE>` でデプロイしてください。

### 4. Frontend — Cloudflare Pages（無料枠）

1. Cloudflare Dashboard → **Workers & Pages** → GitHub リポジトリ `Keita-0025/magician` を接続します。
2. ビルド設定を以下にします：
   - **Root directory**: `frontend`
   - **Build command**: `npm run build`
   - **Build output directory**: `dist`
3. 環境変数には公開 API オリジン `VITE_API_BASE_URL=https://<your-cloud-run-url>` のみを設定してデプロイします（認証トークン等のシークレットはフロント環境変数に設定しません）。
4. SPA ルーティングはハッシュベース（`#/recipes/{id}`）を採用しているため、追加のリダイレクト設定なしで DM の直リンクが動作します（未認証時はロック画面で解除後に該当レシピを表示します）。

### 5. ワンコマンド秘密鍵ローテーション（GCP Secret Manager）

`scripts/rotate-secret.sh` で Secret Manager の新バージョン追加・Cloud Run ローリング反映・実エンドポイント疎通確認・旧バージョン破棄（無料枠 6 バージョン上限内に維持）をまとめて実行できます。秘密値は標準出力・標準エラーに一切出力されません。

```sh
# 実行計画の確認（GCP を変更しない dry-run）
scripts/rotate-secret.sh --secret api-token --dry-run

# パスコード（API_AUTH_TOKEN）を自動生成してローテーション（旧セッショントークンも即時失効）
scripts/rotate-secret.sh --secret api-token

# 任意のパスコードや外部発行シークレットをファイル経由でローテーション（通常ファイル・非シンボリックリンクのみ許可）
scripts/rotate-secret.sh --secret gemini-key --value-file /path/to/new-gemini-key.txt
scripts/rotate-secret.sh --secret ig-secret --value-file /path/to/new-ig-secret.txt
```

対応シークレットキー: `api-token`, `gemini-key`, `ig-verify`, `ig-secret`, `ig-token`, `db-url`（`--project` / `--region` / `--service` で対象を上書き可能）。

### 6. GitHub Actions 自動デプロイ（最小 CD）

`.github/workflows/deploy.yml` は `main` への push（対象パス変更時）および手動 `workflow_dispatch`（`all` / `backend` / `frontend` 指定可）で稼働し、Backend・Frontend それぞれの `concurrency`（`cancel-in-progress: false`）で同一ブランチの同時デプロイを直列化します。

- **Backend（Cloud Run）**: `backend/**`・`migrations/**`・`.github/workflows/deploy.yml` 変更時（または手動実行時）に、Rust の `fmt` / `clippy` / Postgres 結合テストを実行し、通過後に GCP Workload Identity Federation（OIDC・静的 JSON キー不要）で Artifact Registry へイメージを push します。`gcloud run deploy --image` でイメージのみ差し替えるため、既存の環境変数・Secret Manager 参照・実行 SA（`magician-api-runner`）・スケーリング設定は維持されます。デプロイ後に `GET /api/auth/status` で HTTP 200 と `auth_required` を疎通確認します。
- **Frontend（Cloudflare Pages）**: `frontend/**`・`.github/workflows/deploy.yml` 変更時（または手動実行時）に実行されます。`CLOUDFLARE_API_TOKEN` / `CLOUDFLARE_ACCOUNT_ID` が両方設定されている場合のみ検証・ビルド（公開変数 `VITE_API_BASE_URL` のみ注入）・`frontend/dist` へのシークレット識別子非混入チェック・Pages デプロイを行います。両方未設定時は notice を出して安全にスキップし、片方のみ設定されている場合は設定ミスとして失敗させます。
- **Cloudflare Git 連携との併用注意**: 手順 4 の Cloudflare Pages Git 連携を利用している場合は、二重デプロイを避けるため Cloudflare 用 Secrets は未設定のままにしてください。GitHub Actions からの Direct Upload に統一する場合のみ両 Secrets を登録します。

#### 必要な GitHub Repository Variables（非シークレット）

| 変数名 | 用途 |
| --- | --- |
| `GCP_WIF_PROVIDER` | GCP Workload Identity Federation プロバイダーのリソース名（`refs/heads/main` 限定） |
| `GCP_DEPLOYER_SA` | デプロイ用 GCP サービスアカウントのメールアドレス |
| `GCP_PROJECT_ID` | デプロイ先の GCP プロジェクト ID |
| `CLOUD_RUN_REGION` | Cloud Run のリージョン（例: `asia-northeast1`） |
| `CLOUD_RUN_SERVICE` | Cloud Run サービス名（例: `magician-api`） |
| `ARTIFACT_REGISTRY_REPO` | Artifact Registry リポジトリパス（例: `asia-northeast1-docker.pkg.dev/<project>/<repo>`） |
| `CF_PAGES_PROJECT` | Cloudflare Pages プロジェクト名（例: `magician`。Cloudflare デプロイ有効時に必須） |
| `VITE_API_BASE_URL` | フロントエンドビルドに注入する公開 API ベース URL（シークレット不可。Cloudflare デプロイ有効時に必須、Backend 疎通確認のフォールバックにも使用） |

#### 任意の GitHub Repository Secrets（Cloudflare Pages 自動デプロイ有効化時のみ）

| シークレット名 | 用途 |
| --- | --- |
| `CLOUDFLARE_API_TOKEN` | Cloudflare Pages デプロイ権限を持つ API トークン |
| `CLOUDFLARE_ACCOUNT_ID` | 対象 Cloudflare アカウント ID |

---

## 将来の AWS 移行ガイド

本リポジトリはベンダーロックインを避け、そのまま AWS へ移行できる構成になっています。

| 現在の構成 | AWS 移行先 | 移行ポイント |
| --- | --- | --- |
| Cloudflare Pages (`frontend/dist`) | **Amazon S3 + CloudFront** | `npm run build` の静的成果物を S3 に同期し CloudFront で配信。`VITE_API_BASE_URL` を API 独自ドメインへ向けるだけ。 |
| Google Cloud Run (`backend/Dockerfile`) | **ECS Fargate / App Runner / Lambda (Web Adapter)** | `backend/Dockerfile` は `PORT` 環境変数・軽量単一バイナリ対応済み。App Runner や ECS へそのままデプロイ可能（Lambda は AWS Lambda Web Adapter を追加するだけ）。 |
| Neon Postgres | **Amazon RDS for PostgreSQL / Aurora** | `DATABASE_URL` を差し替えるだけで `sqlx::migrate!` と `PgRecipeRepository` がそのまま動作します。 |
| インプロセス `InProcessDispatcher` (`tokio::spawn`) | **Amazon SQS + Worker** | `backend/src/pipeline.rs` の `JobDispatcher` trait を実装した `SqsJobDispatcher` に差し替えるだけで、API と解析ワーカーを疎結合に分離できます。 |

---

## 開発・テストコマンド

```sh
# Rust Backend
cd backend
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test

# Svelte 5 Frontend
cd frontend
npm run check
npm test
npm run build
```
