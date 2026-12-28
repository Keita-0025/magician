<script lang="ts">
  import { compressImageFile } from '../lib/imageCompress';
  import type { IngestRecipeRequest, Recipe } from '../lib/types';

  interface Props {
    open: boolean;
    isDemoMode: boolean;
    onClose: () => void;
    onSubmit: (payload: IngestRecipeRequest) => Promise<Recipe>;
    onCreated: (recipe: Recipe) => void;
  }

  let { open, isDemoMode, onClose, onSubmit, onCreated }: Props = $props();

  let caption = $state('');
  let sourceUrl = $state('');
  let imagePreview = $state<string | null>(null);
  let imageBase64 = $state<string | null>(null);
  let imageMimeType = $state<string | null>(null);
  let imageName = $state<string | null>(null);
  let compressedCoverImage = $state<string | null>(null);
  let useAsCover = $state(true);
  let compressing = $state(false);
  let submitting = $state(false);
  let errorMessage = $state<string | null>(null);
  let fileReadSeq = 0;

  const canClose = $derived(!submitting && !compressing);

  const canSubmit = $derived(
    !submitting &&
      !compressing &&
      (caption.trim().length > 0 ||
        sourceUrl.trim().length > 0 ||
        imageBase64 !== null),
  );

  function resetForm(): void {
    fileReadSeq += 1;
    caption = '';
    sourceUrl = '';
    imagePreview = null;
    imageBase64 = null;
    imageMimeType = null;
    imageName = null;
    compressedCoverImage = null;
    useAsCover = true;
    compressing = false;
    errorMessage = null;
  }

  function handleKeydown(event: KeyboardEvent): void {
    if (open && event.key === 'Escape' && canClose) {
      onClose();
    }
  }

  function readFileAsDataUrl(file: File): Promise<string> {
    return new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => {
        if (typeof reader.result === 'string' && reader.result.includes(',')) {
          resolve(reader.result);
        } else {
          reject(new Error('画像の読み込みに失敗しました。'));
        }
      };
      reader.onerror = () => reject(new Error('画像の読み込みに失敗しました。'));
      reader.readAsDataURL(file);
    });
  }

  async function handleFileChange(event: Event): Promise<void> {
    const input = event.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    input.value = '';
    if (!file) return;

    const mimeLower = (file.type || '').toLowerCase();
    if (!mimeLower.startsWith('image/') || mimeLower === 'image/svg+xml') {
      errorMessage = 'JPEG・PNG・WebP の画像ファイルを選択してください。';
      return;
    }

    if (file.size > 10 * 1024 * 1024) {
      errorMessage = '画像サイズは10MB以下にしてください。';
      return;
    }

    const seq = ++fileReadSeq;
    errorMessage = null;
    compressing = true;
    try {
      const [rawDataUrl, compressed] = await Promise.all([
        readFileAsDataUrl(file),
        compressImageFile(file),
      ]);
      if (seq !== fileReadSeq || !open) return;
      const commaIdx = rawDataUrl.indexOf(',');
      imagePreview = compressed.dataUrl;
      imageBase64 = rawDataUrl.slice(commaIdx + 1);
      imageMimeType = file.type || 'image/jpeg';
      imageName = file.name;
      compressedCoverImage = compressed.dataUrl;
      useAsCover = true;
    } catch (err) {
      if (seq !== fileReadSeq) return;
      clearImage();
      errorMessage =
        err instanceof Error ? err.message : '画像の読み込みに失敗しました。';
    } finally {
      if (seq === fileReadSeq) {
        compressing = false;
      }
    }
  }

  function clearImage(): void {
    fileReadSeq += 1;
    compressing = false;
    imagePreview = null;
    imageBase64 = null;
    imageMimeType = null;
    imageName = null;
    compressedCoverImage = null;
    useAsCover = true;
  }

  async function handleSubmit(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    if (!canSubmit) return;

    submitting = true;
    errorMessage = null;

    const payload: IngestRecipeRequest = {};
    if (caption.trim()) payload.caption = caption.trim();
    if (sourceUrl.trim()) payload.source_url = sourceUrl.trim();
    if (imageBase64 && imageMimeType) {
      payload.image_base64 = imageBase64;
      payload.image_mime_type = imageMimeType;
    }
    if (useAsCover && compressedCoverImage) {
      payload.cover_image = compressedCoverImage;
    }

    try {
      const created = await onSubmit(payload);
      resetForm();
      onCreated(created);
    } catch (err) {
      errorMessage =
        err instanceof Error
          ? `送信に失敗しました: ${err.message}`
          : 'レシピの送信に失敗しました。時間をおいて再度お試しください。';
    } finally {
      submitting = false;
    }
  }
</script>

<svelte:window onkeydown={handleKeydown} />

{#if open}
  <div
    class="modal-backdrop"
    role="presentation"
    onclick={(e) => {
      if (e.target === e.currentTarget && canClose) onClose();
    }}
  >
    <div class="modal-sheet" role="dialog" aria-modal="true" aria-labelledby="ingest-modal-title">
      <div class="sheet-handle" aria-hidden="true"></div>

      <div class="sheet-header">
        <h2 id="ingest-modal-title">レシピを追加</h2>
        <button
          type="button"
          class="sheet-close-btn"
          aria-label="閉じる"
          disabled={!canClose}
          onclick={onClose}
        >
          <svg viewBox="0 0 20 20" width="18" height="18" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" aria-hidden="true">
            <path d="M5.5 5.5l9 9M14.5 5.5l-9 9" />
          </svg>
        </button>
      </div>

      {#if isDemoMode}
        <p class="demo-notice">
          現在はデモ表示中です。送信するとこの端末にローカルレシピとして追加されます。
        </p>
      {/if}

      <form class="ingest-form" onsubmit={handleSubmit}>
        <label class="editor-field">
          <span class="editor-label">キャプション・レシピメモ</span>
          <textarea
            class="editor-textarea"
            rows="4"
            placeholder="Instagram のキャプションや作りたい料理のメモを貼り付けてください"
            bind:value={caption}
            disabled={submitting}
          ></textarea>
        </label>

        <label class="editor-field">
          <span class="editor-label">出典URL（任意）</span>
          <input
            type="url"
            class="editor-input"
            placeholder="https://www.instagram.com/reel/..."
            bind:value={sourceUrl}
            disabled={submitting}
          />
        </label>

        <div class="editor-field">
          <span class="editor-label">写真・スクリーンショット（任意）</span>
          {#if imagePreview}
            <div class="ingest-preview">
              <img src={imagePreview} alt="選択したレシピ画像プレビュー" class="ingest-preview-img" />
              <div class="ingest-preview-meta">
                <span class="ingest-preview-name">{imageName ?? '選択済みの画像'}</span>
                <button
                  type="button"
                  class="text-btn text-btn-muted"
                  disabled={submitting || compressing}
                  onclick={clearImage}
                >
                  削除
                </button>
              </div>
              <label class="cover-checkbox-row">
                <input
                  type="checkbox"
                  bind:checked={useAsCover}
                  disabled={submitting || compressing}
                />
                <span>この写真をカバー写真にも使う</span>
              </label>
            </div>
          {:else}
            <label class="cover-upload-box">
              <input
                type="file"
                accept="image/jpeg,image/png,image/webp"
                class="sr-only"
                disabled={submitting || compressing}
                onchange={handleFileChange}
              />
              <svg viewBox="0 0 24 24" width="20" height="20" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <rect x="3" y="5" width="18" height="14" rx="2.5" />
                <circle cx="9" cy="10" r="1.5" />
                <path d="M21 15.5l-5-4.5-6 6" />
              </svg>
              <span>{compressing ? '画像を処理しています...' : '画像を選ぶ（料理写真・レシピスクショ）'}</span>
            </label>
          {/if}
        </div>

        {#if errorMessage}
          <p class="form-error" role="alert">{errorMessage}</p>
        {/if}

        <div class="ingest-actions">
          <button
            type="button"
            class="inline-outline-btn"
            disabled={!canClose}
            onclick={onClose}
          >
            キャンセル
          </button>
          <button
            type="submit"
            class="accent-btn ingest-submit-btn"
            disabled={!canSubmit}
          >
            {submitting ? '送信中...' : 'レシピを取り込む'}
          </button>
        </div>
      </form>
    </div>
  </div>
{/if}
