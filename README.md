# magician

Instagram DM から投稿・リールを共有するだけで、AI（Gemini API）が材料・分量・手順を自動で整理・再現してくれる最速レシピアプリ。

- Backend: Rust (Axum + Tokio + sqlx) / Google Cloud Run (AWS移植対応)
- Frontend: Svelte 5 SPA (Vite + PWA) / Cloudflare Pages
- Database: PostgreSQL (Neon Postgres / AWS RDS対応)
- AI: Gemini API (Flash系)
- Bot: Meta Instagram Messaging API
