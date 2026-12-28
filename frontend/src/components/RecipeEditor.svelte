<script lang="ts">
  import { compressCoverImage, isSafeCoverImageUrl } from '../lib/imageCompress';
  import type {
    Ingredient,
    Recipe,
    RecipeStep,
    UpdateRecipeRequest,
  } from '../lib/types';

  interface Props {
    recipe: Recipe;
    onCancel: () => void;
    onSave: (id: string, patch: UpdateRecipeRequest) => Promise<boolean>;
    onNotify: (message: string) => void;
  }

  interface DraftIngredient {
    key: string;
    name: string;
    amount: string;
    unit: string;
    note: string;
    group: string;
  }

  interface DraftStep {
    key: string;
    instruction: string;
    tip: string;
  }

  let { recipe, onCancel, onSave, onNotify }: Props = $props();

  let rowSeq = 0;
  function nextKey(prefix: string): string {
    rowSeq += 1;
    return `${prefix}-${rowSeq}`;
  }

  let title = $state('');
  let summary = $state('');
  let servingsText = $state('2');
  let cookTimeText = $state('');
  let tags = $state<string[]>([]);
  let tagInput = $state('');
  let ingredients = $state<DraftIngredient[]>([]);
  let steps = $state<DraftStep[]>([]);
  let coverImage = $state<string | null>(null);
  let initialCoverImage = $state<string | null>(null);

  let titleTouched = $state(false);
  let submitAttempted = $state(false);
  let coverCompressing = $state(false);
  let coverError = $state<string | null>(null);
  let formError = $state<string | null>(null);
  let saving = $state(false);

  let coverRequestSeq = 0;
  let initializedRecipeId = '';

  function createEmptyIngredient(): DraftIngredient {
    return {
      key: nextKey('ing'),
      name: '',
      amount: '',
      unit: '',
      note: '',
      group: '',
    };
  }

  function createEmptyStep(): DraftStep {
    return {
      key: nextKey('step'),
      instruction: '',
      tip: '',
    };
  }

  $effect(() => {
    if (recipe.id === initializedRecipeId) return;
    initializedRecipeId = recipe.id;
    coverRequestSeq += 1;

    title = recipe.title;
    summary = recipe.summary ?? '';
    servingsText = String(recipe.servings || 2);
    cookTimeText =
      recipe.cook_time_minutes !== null && Number.isFinite(recipe.cook_time_minutes)
        ? String(recipe.cook_time_minutes)
        : '';
    tags = [...recipe.tags];
    tagInput = '';
    ingredients =
      recipe.ingredients.length > 0
        ? recipe.ingredients.map((item) => ({
            key: nextKey('ing'),
            name: item.name,
            amount:
              item.amount !== null && Number.isFinite(item.amount) ? String(item.amount) : '',
            unit: item.unit ?? '',
            note: item.note ?? '',
            group: item.group ?? '',
          }))
        : [createEmptyIngredient()];
    steps =
      recipe.steps.length > 0
        ? [...recipe.steps]
            .sort((a, b) => a.order - b.order)
            .map((step) => ({
              key: nextKey('step'),
              instruction: step.instruction,
              tip: step.tip ?? '',
            }))
        : [createEmptyStep()];

    const safeCover = isSafeCoverImageUrl(recipe.cover_image)
      ? recipe.cover_image!.trim()
      : null;
    coverImage = safeCover;
    initialCoverImage = safeCover;
    titleTouched = false;
    submitAttempted = false;
    coverCompressing = false;
    coverError = null;
    formError = null;
  });

  const MAX_COOK_TIME_MINUTES = 2_147_483_647;

  const parsedServings = $derived.by(() => {
    const trimmed = servingsText.trim();
    if (!trimmed) return null;
    const n = Number(trimmed);
    if (!Number.isFinite(n) || n < 0.5 || n > 20) return null;
    return n;
  });

  const isTitleValid = $derived(title.trim().length > 0);
  const isServingsValid = $derived(parsedServings !== null);
  const showTitleError = $derived((titleTouched || submitAttempted) && !isTitleValid);

  const parsedCookTime = $derived.by<{ valid: boolean; value: number | null }>(() => {
    const trimmed = cookTimeText.trim();
    if (!trimmed) return { valid: true, value: null };
    if (!/^\d+$/.test(trimmed)) return { valid: false, value: null };
    const n = Number(trimmed);
    if (!Number.isSafeInteger(n) || n < 0 || n > MAX_COOK_TIME_MINUTES) {
      return { valid: false, value: null };
    }
    return { valid: true, value: n };
  });

  function isIngredientAmountInvalid(row: DraftIngredient): boolean {
    const rawAmount = row.amount.trim();
    if (rawAmount === '') return false;
    const parsed = Number(rawAmount);
    return !Number.isFinite(parsed) || parsed < 0;
  }

  function setFormError(message: string): void {
    formError = message;
    if (typeof window !== 'undefined') {
      window.scrollTo({ top: 0 });
    }
  }

  const hasSafeCover = $derived(isSafeCoverImageUrl(coverImage));
  const saveDisabled = $derived(
    !isTitleValid || !isServingsValid || !parsedCookTime.valid || coverCompressing || saving,
  );

  function addTag(): void {
    const cleaned = tagInput.trim().replace(/^#+/, '').trim();
    if (!cleaned) {
      tagInput = '';
      return;
    }
    if (!tags.includes(cleaned)) {
      tags = [...tags, cleaned];
    }
    tagInput = '';
  }

  function removeTag(target: string): void {
    tags = tags.filter((tag) => tag !== target);
  }

  function handleTagKeydown(event: KeyboardEvent): void {
    if (event.key === 'Enter' && !event.isComposing) {
      event.preventDefault();
      addTag();
    }
  }

  function addIngredientRow(): void {
    ingredients = [...ingredients, createEmptyIngredient()];
  }

  function moveIngredient(index: number, delta: -1 | 1): void {
    const target = index + delta;
    if (target < 0 || target >= ingredients.length) return;
    const next = [...ingredients];
    const [moved] = next.splice(index, 1);
    next.splice(target, 0, moved);
    ingredients = next;
  }

  function removeIngredient(index: number): void {
    ingredients = ingredients.filter((_, i) => i !== index);
  }

  function addStepRow(): void {
    steps = [...steps, createEmptyStep()];
  }

  function moveStep(index: number, delta: -1 | 1): void {
    const target = index + delta;
    if (target < 0 || target >= steps.length) return;
    const next = [...steps];
    const [moved] = next.splice(index, 1);
    next.splice(target, 0, moved);
    steps = next;
  }

  function removeStep(index: number): void {
    steps = steps.filter((_, i) => i !== index);
  }

  async function handleCoverSelect(event: Event): Promise<void> {
    const input = event.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    input.value = '';
    if (!file) return;

    const seq = ++coverRequestSeq;
    coverCompressing = true;
    coverError = null;
    formError = null;

    try {
      const result = await compressCoverImage(file);
      if (seq !== coverRequestSeq) return;
      coverImage = result.dataUrl;
    } catch (err) {
      if (seq !== coverRequestSeq) return;
      coverError =
        err instanceof Error ? err.message : '写真を読み込めませんでした。別の画像をお試しください。';
    } finally {
      if (seq === coverRequestSeq) {
        coverCompressing = false;
      }
    }
  }

  function handleRemoveCover(): void {
    coverRequestSeq += 1;
    coverCompressing = false;
    coverImage = null;
    coverError = null;
  }

  async function handleSubmit(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    if (saving || coverCompressing) return;

    submitAttempted = true;
    formError = null;

    const trimmedTitle = title.trim();
    if (!trimmedTitle) {
      setFormError('料理名を入力してください。');
      return;
    }

    if (parsedServings === null) {
      setFormError('基本の人数は0.5〜20の数値で入力してください。');
      return;
    }

    if (!parsedCookTime.valid) {
      setFormError('調理時間は 0 以上の整数（分）で入力してください。');
      return;
    }

    const cleanedIngredients: Ingredient[] = [];
    for (let i = 0; i < ingredients.length; i += 1) {
      const row = ingredients[i];
      const name = row.name.trim();
      if (!name) continue;

      const rawAmount = row.amount.trim();
      let amount: number | null = null;
      if (rawAmount !== '') {
        const parsed = Number(rawAmount);
        if (!Number.isFinite(parsed) || parsed < 0) {
          setFormError(`材料「${name}」の分量は 0 以上の数値で入力してください。`);
          return;
        }
        amount = parsed;
      }

      cleanedIngredients.push({
        name,
        amount,
        unit: row.unit.trim(),
        note: row.note.trim() || null,
        group: row.group.trim() || null,
      });
    }

    const cleanedSteps: RecipeStep[] = steps
      .map((row) => ({
        instruction: row.instruction.trim(),
        tip: row.tip.trim() || null,
      }))
      .filter((row) => row.instruction.length > 0)
      .map((row, index) => ({
        order: index + 1,
        instruction: row.instruction,
        tip: row.tip,
      }));

    const patch: UpdateRecipeRequest = {
      title: trimmedTitle,
      summary: summary.trim(),
      servings: parsedServings,
      cook_time_minutes: parsedCookTime.value,
      tags: [...tags],
      ingredients: cleanedIngredients,
      steps: cleanedSteps,
    };

    if (coverImage !== initialCoverImage) {
      patch.cover_image = coverImage;
    }

    saving = true;
    try {
      const ok = await onSave(recipe.id, patch);
      if (!ok) {
        setFormError('保存できませんでした。内容と通信状況を確認してください。');
      }
    } catch {
      onNotify('レシピを保存できませんでした');
      setFormError('保存中にエラーが発生しました。もう一度お試しください。');
    } finally {
      saving = false;
    }
  }
</script>

<form class="editor-view" novalidate onsubmit={handleSubmit}>
  <header class="sticky-bar editor-bar">
    <button
      type="button"
      class="bar-text-btn"
      disabled={saving}
      onclick={onCancel}
    >
      キャンセル
    </button>

    <h1 class="editor-bar-title">レシピを編集</h1>

    <button
      type="submit"
      class="btn-primary bar-save-btn"
      disabled={saveDisabled}
    >
      {saving ? '保存中...' : '保存'}
    </button>
  </header>

  <div class="editor-body">
    {#if formError}
      <p class="inline-error-banner" role="alert">{formError}</p>
    {/if}

    <section class="editor-section" aria-label="カバー写真">
      <h2 class="section-title">カバー写真</h2>

      {#if hasSafeCover && coverImage}
        <div class="editor-cover-preview">
          <img src={coverImage} alt="カバー写真のプレビュー" class="editor-cover-img" />
        </div>
        <div class="editor-cover-actions">
          <label
            class={saving || coverCompressing
              ? 'btn-secondary cover-picker-btn is-disabled'
              : 'btn-secondary cover-picker-btn'}
          >
            <input
              type="file"
              accept="image/*"
              class="sr-only"
              disabled={saving || coverCompressing}
              onchange={handleCoverSelect}
            />
            <svg viewBox="0 0 20 20" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <rect x="2.5" y="4" width="15" height="12" rx="2" />
              <circle cx="7.5" cy="8.2" r="1.2" />
              <path d="M17.5 13l-4.2-4.2-5.3 5.2" />
            </svg>
            <span>{coverCompressing ? '写真を圧縮中...' : '写真を差し替える'}</span>
          </label>

          <button
            type="button"
            class="btn-ghost-danger"
            disabled={saving || coverCompressing}
            onclick={handleRemoveCover}
          >
            写真を削除
          </button>
        </div>
      {:else}
        <label
          class={saving || coverCompressing
            ? 'editor-add-photo-btn is-disabled'
            : 'editor-add-photo-btn'}
        >
          <input
            type="file"
            accept="image/*"
            class="sr-only"
            disabled={saving || coverCompressing}
            onchange={handleCoverSelect}
          />
          <svg viewBox="0 0 20 20" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true">
            <path d="M10 4.5v11M4.5 10h11" />
          </svg>
          <span>{coverCompressing ? '写真を圧縮中...' : 'カバー写真を追加'}</span>
        </label>
      {/if}

      {#if coverError}
        <p class="field-error" role="alert">{coverError}</p>
      {/if}
    </section>

    <section class="editor-section" aria-label="基本情報">
      <h2 class="section-title">基本情報</h2>

      <div class="editor-fields">
        <label class="field">
          <span class="field-label">料理名 <span class="required-mark">必須</span></span>
          <input
            type="text"
            class={showTitleError ? 'input-control invalid' : 'input-control'}
            placeholder="例: 皮パリ照り焼きチキン"
            bind:value={title}
            disabled={saving}
            onblur={() => (titleTouched = true)}
          />
          {#if showTitleError}
            <span class="field-error" role="alert">料理名を入力してください</span>
          {/if}
        </label>

        <label class="field">
          <span class="field-label">一言メモ</span>
          <textarea
            rows="2"
            class="input-control"
            placeholder="味の特徴やひとこと説明"
            bind:value={summary}
            disabled={saving}
          ></textarea>
        </label>

        <div class="editor-two-col">
          <label class="field">
            <span class="field-label">基本の人数</span>
            <input
              type="text"
              inputmode="decimal"
              class={!isServingsValid ? 'input-control invalid' : 'input-control'}
              aria-invalid={!isServingsValid ? 'true' : undefined}
              bind:value={servingsText}
              disabled={saving}
            />
            {#if !isServingsValid}
              <span class="field-error" role="alert">基本の人数は0.5〜20の数値で入力してください</span>
            {/if}
          </label>

          <label class="field">
            <span class="field-label">調理時間（分）</span>
            <input
              type="text"
              inputmode="numeric"
              placeholder="任意"
              class={!parsedCookTime.valid ? 'input-control invalid' : 'input-control'}
              aria-invalid={!parsedCookTime.valid ? 'true' : undefined}
              bind:value={cookTimeText}
              disabled={saving}
            />
            {#if !parsedCookTime.valid}
              <span class="field-error" role="alert">0以上の整数で入力</span>
            {/if}
          </label>
        </div>

        <div class="field">
          <span class="field-label">タグ</span>
          {#if tags.length > 0}
            <div class="editor-tag-list">
              {#each tags as tag (tag)}
                <span class="editor-tag-item">
                  <span>#{tag}</span>
                  <button
                    type="button"
                    class="tag-remove-btn"
                    aria-label={`タグ「${tag}」を削除`}
                    disabled={saving}
                    onclick={() => removeTag(tag)}
                  >
                    <svg viewBox="0 0 16 16" width="12" height="12" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true">
                      <path d="M4 4l8 8M12 4l-8 8" />
                    </svg>
                  </button>
                </span>
              {/each}
            </div>
          {/if}

          <div class="tag-input-row">
            <input
              type="text"
              class="input-control"
              placeholder="タグを追加（例: 時短）"
              aria-label="新しいタグ"
              bind:value={tagInput}
              disabled={saving}
              onkeydown={handleTagKeydown}
            />
            <button
              type="button"
              class="btn-secondary tag-add-btn"
              disabled={saving || !tagInput.trim()}
              onclick={addTag}
            >
              追加
            </button>
          </div>
        </div>
      </div>
    </section>

    <section class="editor-section" aria-label="材料">
      <div class="section-head">
        <h2 class="section-title">材料</h2>
        <span class="section-subcount">{ingredients.length}行</span>
      </div>

      <div class="editor-rows">
        {#each ingredients as item, index (item.key)}
          <div class="editor-row-item">
            <div class="editor-row-top">
              <input
                type="text"
                class="input-control ing-edit-name"
                placeholder="材料名"
                aria-label={`材料${index + 1}の名前`}
                bind:value={item.name}
                disabled={saving}
              />

              <div class="row-order-actions">
                <button
                  type="button"
                  class="row-icon-btn"
                  aria-label={`材料${index + 1}を上に移動`}
                  disabled={saving || index === 0}
                  onclick={() => moveIngredient(index, -1)}
                >
                  <svg viewBox="0 0 16 16" width="15" height="15" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                    <path d="M8 12.5V3.5M4.5 7L8 3.5 11.5 7" />
                  </svg>
                </button>
                <button
                  type="button"
                  class="row-icon-btn"
                  aria-label={`材料${index + 1}を下に移動`}
                  disabled={saving || index === ingredients.length - 1}
                  onclick={() => moveIngredient(index, 1)}
                >
                  <svg viewBox="0 0 16 16" width="15" height="15" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                    <path d="M8 3.5v9M4.5 9L8 12.5 11.5 9" />
                  </svg>
                </button>
                <button
                  type="button"
                  class="row-icon-btn row-delete-btn"
                  aria-label={`材料${index + 1}を削除`}
                  disabled={saving}
                  onclick={() => removeIngredient(index)}
                >
                  <svg viewBox="0 0 16 16" width="15" height="15" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" aria-hidden="true">
                    <path d="M4.2 4.2l7.6 7.6M11.8 4.2l-7.6 7.6" />
                  </svg>
                </button>
              </div>
            </div>

            <div class="ing-edit-qty-row">
              <input
                type="text"
                inputmode="decimal"
                class={isIngredientAmountInvalid(item)
                  ? 'input-control ing-edit-amount invalid'
                  : 'input-control ing-edit-amount'}
                aria-invalid={isIngredientAmountInvalid(item) ? 'true' : undefined}
                placeholder="分量"
                aria-label={`材料${index + 1}の分量`}
                bind:value={item.amount}
                disabled={saving}
              />
              <input
                type="text"
                class="input-control ing-edit-unit"
                placeholder="単位（g / 大さじ）"
                aria-label={`材料${index + 1}の単位`}
                bind:value={item.unit}
                disabled={saving}
              />
            </div>

            <div class="ing-edit-meta-row">
              <input
                type="text"
                class="input-control"
                placeholder="下ごしらえメモ（任意）"
                aria-label={`材料${index + 1}の下ごしらえメモ`}
                bind:value={item.note}
                disabled={saving}
              />
              <input
                type="text"
                class="input-control"
                placeholder="グループ（任意）"
                aria-label={`材料${index + 1}のグループ名`}
                bind:value={item.group}
                disabled={saving}
              />
            </div>
          </div>
        {/each}
      </div>

      <button
        type="button"
        class="editor-add-row-btn"
        disabled={saving}
        onclick={addIngredientRow}
      >
        <svg viewBox="0 0 16 16" width="15" height="15" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true">
          <path d="M8 3.5v9M3.5 8h9" />
        </svg>
        <span>材料を追加</span>
      </button>
    </section>

    <section class="editor-section" aria-label="作り方">
      <div class="section-head">
        <h2 class="section-title">作り方</h2>
        <span class="section-subcount">{steps.length}手順</span>
      </div>

      <div class="editor-rows">
        {#each steps as step, index (step.key)}
          <div class="editor-row-item">
            <div class="editor-step-head">
              <span class="editor-step-num">{index + 1}</span>
              <div class="row-order-actions">
                <button
                  type="button"
                  class="row-icon-btn"
                  aria-label={`手順${index + 1}を上に移動`}
                  disabled={saving || index === 0}
                  onclick={() => moveStep(index, -1)}
                >
                  <svg viewBox="0 0 16 16" width="15" height="15" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                    <path d="M8 12.5V3.5M4.5 7L8 3.5 11.5 7" />
                  </svg>
                </button>
                <button
                  type="button"
                  class="row-icon-btn"
                  aria-label={`手順${index + 1}を下に移動`}
                  disabled={saving || index === steps.length - 1}
                  onclick={() => moveStep(index, 1)}
                >
                  <svg viewBox="0 0 16 16" width="15" height="15" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                    <path d="M8 3.5v9M4.5 9L8 12.5 11.5 9" />
                  </svg>
                </button>
                <button
                  type="button"
                  class="row-icon-btn row-delete-btn"
                  aria-label={`手順${index + 1}を削除`}
                  disabled={saving}
                  onclick={() => removeStep(index)}
                >
                  <svg viewBox="0 0 16 16" width="15" height="15" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" aria-hidden="true">
                    <path d="M4.2 4.2l7.6 7.6M11.8 4.2l-7.6 7.6" />
                  </svg>
                </button>
              </div>
            </div>

            <textarea
              rows="2"
              class="input-control"
              placeholder="調理の手順を入力"
              aria-label={`手順${index + 1}の内容`}
              bind:value={step.instruction}
              disabled={saving}
            ></textarea>

            <input
              type="text"
              class="input-control"
              placeholder="コツ（任意）"
              aria-label={`手順${index + 1}のコツ`}
              bind:value={step.tip}
              disabled={saving}
            />
          </div>
        {/each}
      </div>

      <button
        type="button"
        class="editor-add-row-btn"
        disabled={saving}
        onclick={addStepRow}
      >
        <svg viewBox="0 0 16 16" width="15" height="15" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true">
          <path d="M8 3.5v9M3.5 8h9" />
        </svg>
        <span>手順を追加</span>
      </button>
    </section>
  </div>
</form>
