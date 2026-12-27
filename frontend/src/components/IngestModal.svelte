<script lang="ts">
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
  let submitting = $state(false);
  let errorMessage = $state<string | null>(null);

  const canSubmit = $derived(
    !submitting &&
      (caption.trim().length > 0 ||
        sourceUrl.trim().length > 0 ||
        imageBase64 !== null),
  );

  function resetForm(): void {
    caption = '';
    sourceUrl = '';
    imagePreview = null;
    imageBase64 = null;
    imageMimeType = null;
    imageName = null;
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
    if (!file) return;

    if (!file.type.startsWith('image/')) {
      errorMessage = '画像ファイルを選択してください。';
      return;
    }

    if (file.size > 10 * 1024 * 1024) {
      errorMessage = '画像サイズは10MB以下にしてください。';
      return;
    }

    errorMessage = null;
    const reader = new FileReader();
    reader.onload = () => {
      const result = typeof reader.result === 'string' ? reader.result : '';
      const commaIdx = result.indexOf(',');
      if (commaIdx === -1) {
        errorMessage = '画像の読み込みに失敗しました。';
        return;
      }
      imagePreview = result;
      imageBase64 = result.slice(commaIdx + 1);
      imageMimeType = file.type || 'image/jpeg';
      imageName = file.name;
    };
    reader.onerror = () => {
      errorMessage = '画像の読み込みに失敗しました。';
    };
    reader.readAsDataURL(file);
  }

  function clearImage(): void {
    imagePreview = null;
    imageBase64 = null;
    imageMimeType = null;
    imageName = null;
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
  <div class="modal-backdrop" role="presentation" onclick={(e) => {
    if (e.target === e.currentTarget && !submitting) onClose();
  }}>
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
          <svg viewBox="0 0 20 20" width="20" height="20" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round">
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
            placeholder="Instagramのキャプションや作りたい料理のメモを貼り付けてください"
            bind:value={caption}
            disabled={submitting}
          ></textarea>
        </label>

        <label class="field">
          <span class="field-label">出典URL（任意）</span>
          <input
            type="url"
            placeholder="https://www.instagram.com/reel/..."
            bind:value={sourceUrl}
            disabled={submitting}
          />
        </label>

        <div class="field">
          <span class="field-label">写真・スクリーンショット（任意）</span>
          {#if imagePreview}
            <div class="preview-card">
              <img src={imagePreview} alt="選択したレシピ画像プレビュー" class="preview-img" />
              <div class="preview-meta">
                <span class="preview-name">{imageName ?? '選択済みの画像'}</span>
                <button
                  type="button"
                  class="remove-img-btn"
                  disabled={submitting}
                  onclick={clearImage}
                >
                  削除
                </button>
              </div>
            </div>
          {:else}
            <label class="upload-box">
              <input
                type="file"
                accept="image/*"
                class="sr-only"
                disabled={submitting}
                onchange={handleFileChange}
              />
              <svg viewBox="0 0 24 24" width="22" height="22" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <rect x="3" y="5" width="18" height="14" rx="3" />
                <circle cx="9" cy="10" r="1.5" />
                <path d="M21 15.5l-5-4.5-6 6" />
              </svg>
              <span>画像を選ぶ（料理写真・レシピスクショ）</span>
            </label>
          {/if}
        </div>

        {#if errorMessage}
          <p class="form-error" role="alert">{errorMessage}</p>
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
            {submitting ? '送信中...' : 'レシピを取り込む'}
          </button>
        </div>
      </form>
    </div>
  </div>
{/if}
