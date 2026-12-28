<script lang="ts">
  import { compressCoverImage } from '../lib/imageCompress';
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
  let useAsCover = $state(true);
  let imageReading = $state(false);
  let compressedCoverUrl = $state<string | null>(null);
  let coverCompressing = $state(false);
  let coverCompressError = $state<string | null>(null);
  let submitting = $state(false);
  let errorMessage = $state<string | null>(null);

  let fileRequestSeq = 0;

  const canSubmit = $derived(
    !submitting &&
      !imageReading &&
      !coverCompressing &&
      (caption.trim().length > 0 ||
        sourceUrl.trim().length > 0 ||
        imageBase64 !== null),
  );

  function clearImage(): void {
    fileRequestSeq += 1;
    imageReading = false;
    imagePreview = null;
    imageBase64 = null;
    imageMimeType = null;
    imageName = null;
    useAsCover = true;
    compressedCoverUrl = null;
    coverCompressing = false;
    coverCompressError = null;
  }

  function resetForm(): void {
    caption = '';
    sourceUrl = '';
    clearImage();
    errorMessage = null;
  }

  function handleKeydown(event: KeyboardEvent): void {
    if (open && event.key === 'Escape' && !submitting) {
      onClose();
    }
  }

  function handleFileChange(event: Event): void {
    const input = event.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    input.value = '';
    if (!file) return;

    const baseMime = (file.type || '').split(';')[0].trim().toLowerCase();
    if (baseMime === 'image/svg+xml') {
      errorMessage = 'SVG形式の画像は使用できません。JPEG・PNG・WebPを選択してください。';
      return;
    }

    if (!baseMime.startsWith('image/')) {
      errorMessage = '画像ファイルを選択してください。';
      return;
    }

    if (file.size > 10 * 1024 * 1024) {
      errorMessage = '画像サイズは10MB以下にしてください。';
      return;
    }

    const seq = ++fileRequestSeq;
    errorMessage = null;
    imageReading = true;
    imagePreview = null;
    imageBase64 = null;
    imageMimeType = null;
    imageName = null;
    compressedCoverUrl = null;
    coverCompressError = null;
    coverCompressing = true;

    const reader = new FileReader();
    reader.onload = () => {
      if (seq !== fileRequestSeq) return;
      imageReading = false;
      const result = typeof reader.result === 'string' ? reader.result : '';
      const commaIdx = result.indexOf(',');
      if (commaIdx === -1) {
        fileRequestSeq += 1;
        imagePreview = null;
        imageBase64 = null;
        imageMimeType = null;
        imageName = null;
        compressedCoverUrl = null;
        coverCompressing = false;
        errorMessage = '画像の読み込みに失敗しました。';
        return;
      }
      imagePreview = result;
      imageBase64 = result.slice(commaIdx + 1);
      imageMimeType = baseMime || 'image/jpeg';
      imageName = file.name;
    };
    reader.onerror = () => {
      if (seq !== fileRequestSeq) return;
      fileRequestSeq += 1;
      imageReading = false;
      imagePreview = null;
      imageBase64 = null;
      imageMimeType = null;
      imageName = null;
      compressedCoverUrl = null;
      coverCompressing = false;
      errorMessage = '画像の読み込みに失敗しました。';
    };
    reader.readAsDataURL(file);

    void compressCoverImage(file)
      .then((compressed) => {
        if (seq !== fileRequestSeq) return;
        compressedCoverUrl = compressed.dataUrl;
      })
      .catch((err) => {
        if (seq !== fileRequestSeq) return;
        coverCompressError =
          err instanceof Error
            ? err.message
            : 'カバー写真用の圧縮に失敗しました（取り込み自体は続行できます）。';
      })
      .finally(() => {
        if (seq === fileRequestSeq) {
          coverCompressing = false;
        }
      });
  }

  async function handleSubmit(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    if (!canSubmit || imageReading || coverCompressing) return;

    submitting = true;
    errorMessage = null;

    const payload: IngestRecipeRequest = {};
    if (caption.trim()) payload.caption = caption.trim();
    if (sourceUrl.trim()) payload.source_url = sourceUrl.trim();
    if (imageBase64 && imageMimeType) {
      payload.image_base64 = imageBase64;
      payload.image_mime_type = imageMimeType;
    }
    if (useAsCover && imageBase64 && compressedCoverUrl) {
      payload.cover_image = compressedCoverUrl;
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
      if (e.target === e.currentTarget && !submitting) onClose();
    }}
  >
    <div class="modal-sheet" role="dialog" aria-modal="true" aria-labelledby="ingest-modal-title">
      <div class="sheet-handle" aria-hidden="true"></div>

      <div class="sheet-header">
        <h2 id="ingest-modal-title">レシピを追加</h2>
        <button
          type="button"
          class="close-btn"
          aria-label="閉じる"
          disabled={submitting}
          onclick={onClose}
        >
          <svg viewBox="0 0 20 20" width="18" height="18" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true">
            <path d="M5.5 5.5l9 9M14.5 5.5l-9 9" />
          </svg>
        </button>
      </div>

      {#if isDemoMode}
        <p class="demo-notice">
          現在はオフラインデモ表示中です。送信するとこの端末にローカルレシピとして追加されます。
        </p>
      {/if}

      <form class="ingest-form" onsubmit={handleSubmit}>
        <label class="field">
          <span class="field-label">キャプション・レシピメモ</span>
          <textarea
            rows="4"
            class="input-control"
            placeholder="Instagramのキャプションや作りたい料理のメモを貼り付けてください"
            bind:value={caption}
            disabled={submitting}
          ></textarea>
        </label>

        <label class="field">
          <span class="field-label">出典URL（任意）</span>
          <input
            type="url"
            class="input-control"
            placeholder="https://www.instagram.com/reel/..."
            bind:value={sourceUrl}
            disabled={submitting}
          />
        </label>

        <div class="field">
          <span class="field-label">写真・スクリーンショット（任意）</span>
          {#if imagePreview}
            <div class="preview-block">
              <div class="preview-row">
                <img src={imagePreview} alt="選択したレシピ画像プレビュー" class="preview-img" />
                <div class="preview-meta">
                  <span class="preview-name">{imageName ?? '選択済みの画像'}</span>
                  <button
                    type="button"
                    class="btn-ghost-danger"
                    disabled={submitting}
                    onclick={clearImage}
                  >
                    削除
                  </button>
                </div>
              </div>

              <label class="cover-option-row">
                <input
                  type="checkbox"
                  bind:checked={useAsCover}
                  disabled={submitting}
                />
                <span>この写真をカバー写真にも使う</span>
              </label>

              {#if imageReading}
                <p class="cover-status-hint" role="status">画像を読み込み中...</p>
              {:else if coverCompressing}
                <p class="cover-status-hint" role="status">カバー写真を圧縮中...</p>
              {:else if coverCompressError && useAsCover}
                <p class="field-error" role="alert">{coverCompressError}</p>
              {/if}
            </div>
          {:else}
            <label class={submitting || imageReading ? 'upload-box is-disabled' : 'upload-box'}>
              <input
                type="file"
                accept="image/*"
                class="sr-only"
                disabled={submitting || imageReading}
                onchange={handleFileChange}
              />
              <svg viewBox="0 0 20 20" width="18" height="18" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <rect x="2.5" y="4" width="15" height="12" rx="2" />
                <circle cx="7.5" cy="8.2" r="1.2" />
                <path d="M17.5 13l-4.2-4.2-5.3 5.2" />
              </svg>
              <span>
                {imageReading ? '画像を読み込み中...' : '画像を選ぶ（料理写真・レシピスクショ）'}
              </span>
            </label>
            {#if imageReading}
              <p class="cover-status-hint" role="status">画像を読み込み中...</p>
            {:else if coverCompressing}
              <p class="cover-status-hint" role="status">カバー写真を圧縮中...</p>
            {/if}
          {/if}
        </div>

        {#if errorMessage}
          <p class="inline-error-banner" role="alert">{errorMessage}</p>
        {/if}

        <div class="form-actions">
          <button
            type="button"
            class="btn-secondary"
            disabled={submitting}
            onclick={onClose}
          >
            キャンセル
          </button>
          <button
            type="submit"
            class="btn-primary submit-btn"
            disabled={!canSubmit}
          >
            {submitting
              ? '送信中...'
              : imageReading || coverCompressing
                ? '画像を準備中...'
                : 'レシピを取り込む'}
          </button>
        </div>
      </form>
    </div>
  </div>
{/if}
