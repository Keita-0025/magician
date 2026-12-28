<script lang="ts">
  import { compressImageFile, getSafeCoverImage } from '../lib/imageCompress';
  import {
    MAX_COOK_TIME_MINUTES,
    type Ingredient,
    type Recipe,
    type RecipeStep,
    type UpdateRecipeRequest,
  } from '../lib/types';

  interface Props {
    recipe: Recipe;
    onCancel: () => void;
    onSave: (id: string, patch: UpdateRecipeRequest) => Promise<void>;
  }

  interface EditableIngredient {
    _key: number;
    name: string;
    amountText: string;
    unit: string;
    note: string;
    group: string;
  }

  interface EditableStep {
    _key: number;
    instruction: string;
    tip: string;
  }

  let { recipe, onCancel, onSave }: Props = $props();

  let nextKey = 1;
  function allocateKey(): number {
    return nextKey++;
  }

  let title = $state('');
  let summary = $state('');
  let servingsText = $state('2');
  let cookTimeText = $state('');
  let tags = $state<string[]>([]);
  let tagInput = $state('');
  let ingredients = $state<EditableIngredient[]>([]);
  let steps = $state<EditableStep[]>([]);
  let coverImage = $state<string | null>(null);
  let initialCoverImage = $state<string | null>(null);
  let compressing = $state(false);
  let saving = $state(false);
  let errorMessage = $state<string | null>(null);

  function showFormError(message: string): void {
    errorMessage = message;
    if (typeof window !== 'undefined') {
      window.scrollTo({ top: 0, behavior: 'smooth' });
    }
  }

  let initializedRecipeId = '';
  $effect(() => {
    if (recipe.id === initializedRecipeId) return;
    initializedRecipeId = recipe.id;
    title = recipe.title;
    summary = recipe.summary ?? '';
    servingsText = String(recipe.servings > 0 ? recipe.servings : 2);
    cookTimeText =
      recipe.cook_time_minutes !== null && recipe.cook_time_minutes !== undefined
        ? String(recipe.cook_time_minutes)
        : '';
    tags = [...recipe.tags];
    tagInput = '';
    ingredients = recipe.ingredients.map((item) => ({
      _key: allocateKey(),
      name: item.name,
      amountText: item.amount === null || item.amount === undefined ? '' : String(item.amount),
      unit: item.unit ?? '',
      note: item.note ?? '',
      group: item.group ?? '',
    }));
    steps = [...recipe.steps]
      .sort((a, b) => a.order - b.order)
      .map((step) => ({
        _key: allocateKey(),
        instruction: step.instruction,
        tip: step.tip ?? '',
      }));
    const safeCover = getSafeCoverImage(recipe.cover_image);
    coverImage = safeCover;
    initialCoverImage = safeCover;
    errorMessage = null;
  });

  const canSave = $derived(!saving && !compressing && title.trim().length > 0);

  async function handleCoverFileChange(event: Event): Promise<void> {
    const input = event.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    input.value = '';
    if (!file) return;

    errorMessage = null;
    compressing = true;
    try {
      const compressed = await compressImageFile(file);
      coverImage = compressed.dataUrl;
    } catch (err) {
      showFormError(
        err instanceof Error ? err.message : 'カバー写真の読み込みに失敗しました。',
      );
    } finally {
      compressing = false;
    }
  }

  function removeCoverImage(): void {
    coverImage = null;
  }

  function addTag(): void {
    const cleaned = tagInput.trim().replace(/^#+/, '').trim();
    if (!cleaned) return;
    if (!tags.includes(cleaned)) {
      tags = [...tags, cleaned];
    }
    tagInput = '';
  }

  function removeTag(tag: string): void {
    tags = tags.filter((item) => item !== tag);
  }

  function handleTagKeydown(event: KeyboardEvent): void {
    if (event.isComposing || event.keyCode === 229) return;
    if (event.key === 'Enter') {
      event.preventDefault();
      addTag();
    }
  }

  function addIngredient(): void {
    ingredients = [
      ...ingredients,
      {
        _key: allocateKey(),
        name: '',
        amountText: '',
        unit: '',
        note: '',
        group: '',
      },
    ];
  }

  function removeIngredient(index: number): void {
    ingredients = ingredients.filter((_, idx) => idx !== index);
  }

  function moveIngredient(index: number, delta: -1 | 1): void {
    const target = index + delta;
    if (target < 0 || target >= ingredients.length) return;
    const copy = [...ingredients];
    const [moved] = copy.splice(index, 1);
    copy.splice(target, 0, moved);
    ingredients = copy;
  }

  function addStep(): void {
    steps = [
      ...steps,
      {
        _key: allocateKey(),
        instruction: '',
        tip: '',
      },
    ];
  }

  function removeStep(index: number): void {
    steps = steps.filter((_, idx) => idx !== index);
  }

  function moveStep(index: number, delta: -1 | 1): void {
    const target = index + delta;
    if (target < 0 || target >= steps.length) return;
    const copy = [...steps];
    const [moved] = copy.splice(index, 1);
    copy.splice(target, 0, moved);
    steps = copy;
  }

  async function handleSubmit(event?: Event): Promise<void> {
    event?.preventDefault();
    if (!canSave) return;

    errorMessage = null;
    const trimmedTitle = title.trim();
    if (!trimmedTitle) {
      showFormError('料理名を入力してください。');
      return;
    }

    const rawServings = String(servingsText ?? '').trim();
    const parsedServings = Number(rawServings);
    if (!rawServings || !Number.isFinite(parsedServings) || parsedServings <= 0) {
      showFormError('基本人数は0より大きい数値を入力してください。');
      return;
    }

    const rawCookTime = String(cookTimeText ?? '').trim();
    let parsedCookTime: number | null = null;
    if (rawCookTime.length > 0) {
      const num = Number(rawCookTime);
      if (
        !Number.isFinite(num) ||
        !Number.isInteger(num) ||
        num < 0 ||
        num > MAX_COOK_TIME_MINUTES
      ) {
        showFormError('調理時間は0以上の有効な整数（分）で入力してください。');
        return;
      }
      parsedCookTime = num;
    }

    const builtIngredients: Ingredient[] = [];
    for (const row of ingredients) {
      const name = row.name.trim();
      if (!name) continue;
      const amountRaw = String(row.amountText ?? '').trim();
      let amount: number | null = null;
      if (amountRaw.length > 0) {
        const parsedAmount = Number(amountRaw);
        if (!Number.isFinite(parsedAmount) || parsedAmount < 0) {
          showFormError(`材料「${name}」の分量は0以上の数値で入力してください。`);
          return;
        }
        amount = parsedAmount;
      }
      builtIngredients.push({
        name,
        amount,
        unit: row.unit.trim(),
        note: row.note.trim() || null,
        group: row.group.trim() || null,
      });
    }

    const builtSteps: RecipeStep[] = steps
      .map((row) => ({
        instruction: row.instruction.trim(),
        tip: row.tip.trim() || null,
      }))
      .filter((row) => row.instruction.length > 0)
      .map((row, idx) => ({
        order: idx + 1,
        instruction: row.instruction,
        tip: row.tip,
      }));

    const patch: UpdateRecipeRequest = {
      title: trimmedTitle,
      summary: summary.trim(),
      servings: parsedServings,
      cook_time_minutes: parsedCookTime,
      tags: [...tags],
      ingredients: builtIngredients,
      steps: builtSteps,
    };

    if (coverImage !== initialCoverImage) {
      patch.cover_image = coverImage;
    }

    saving = true;
    try {
      await onSave(recipe.id, patch);
    } catch (err) {
      showFormError(
        err instanceof Error
          ? `保存に失敗しました: ${err.message}`
          : '保存に失敗しました。時間をおいて再度お試しください。',
      );
    } finally {
      saving = false;
    }
  }
</script>

<div class="editor-view">
  <header class="nav-bar nav-bar-bordered editor-nav-bar">
    <button
      type="button"
      class="nav-text-btn editor-nav-left"
      disabled={saving}
      onclick={onCancel}
    >
      キャンセル
    </button>

    <h1 class="nav-center-title">編集</h1>

    <button
      type="button"
      class="nav-save-btn editor-nav-right"
      disabled={!canSave}
      onclick={handleSubmit}
    >
      {saving ? '保存中...' : '保存'}
    </button>
  </header>

  <form class="editor-form" onsubmit={handleSubmit}>
    {#if errorMessage}
      <p class="form-error" role="alert">{errorMessage}</p>
    {/if}

    <section class="editor-field" aria-label="カバー写真">
      <span class="editor-label">カバー写真</span>
      {#if coverImage}
        <div class="editor-cover-wrap">
          <img src={coverImage} alt="カバー写真プレビュー" class="editor-cover-img" />
          <div class="editor-cover-actions">
            <label class="text-btn">
              <input
                type="file"
                accept="image/jpeg,image/png,image/webp"
                class="sr-only"
                disabled={saving || compressing}
                onchange={handleCoverFileChange}
              />
              {compressing ? '圧縮中...' : '写真を差し替える'}
            </label>
            <button
              type="button"
              class="text-btn text-btn-muted"
              disabled={saving || compressing}
              onclick={removeCoverImage}
            >
              写真を削除
            </button>
          </div>
        </div>
      {:else}
        <label class="cover-upload-box">
          <input
            type="file"
            accept="image/jpeg,image/png,image/webp"
            class="sr-only"
            disabled={saving || compressing}
            onchange={handleCoverFileChange}
          />
          <svg viewBox="0 0 24 24" width="20" height="20" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
            <rect x="3" y="5" width="18" height="14" rx="2.5" />
            <circle cx="9" cy="10" r="1.5" />
            <path d="M21 15.5l-5-4.5-6 6" />
          </svg>
          <span>{compressing ? '写真を圧縮しています...' : 'カバー写真を追加（自動で軽量化）'}</span>
        </label>
      {/if}
    </section>

    <label class="editor-field">
      <span class="editor-label">料理名 <span class="required-mark">必須</span></span>
      <input
        type="text"
        class="editor-input"
        placeholder="例: 皮パリ極上照り焼きチキン"
        bind:value={title}
        disabled={saving}
        required
      />
    </label>

    <label class="editor-field">
      <span class="editor-label">一言メモ</span>
      <textarea
        class="editor-textarea"
        rows="2"
        placeholder="料理の特徴やポイントを一言で"
        bind:value={summary}
        disabled={saving}
      ></textarea>
    </label>

    <div class="editor-row-2col">
      <label class="editor-field">
        <span class="editor-label">基本人数</span>
        <div class="input-suffix-wrap">
          <input
            type="text"
            class="editor-input"
            inputmode="decimal"
            placeholder="2"
            bind:value={servingsText}
            disabled={saving}
          />
          <span class="input-suffix">人前</span>
        </div>
      </label>

      <label class="editor-field">
        <span class="editor-label">調理時間</span>
        <div class="input-suffix-wrap">
          <input
            type="text"
            class="editor-input"
            inputmode="numeric"
            placeholder="未設定"
            bind:value={cookTimeText}
            disabled={saving}
          />
          <span class="input-suffix">分</span>
        </div>
      </label>
    </div>

    <section class="editor-field" aria-label="タグ">
      <span class="editor-label">タグ</span>
      {#if tags.length > 0}
        <div class="editor-tags-list">
          {#each tags as tag (tag)}
            <span class="editor-tag-item">
              <span>#{tag}</span>
              <button
                type="button"
                class="tag-remove-btn"
                aria-label={`${tag}を削除`}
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
      <div class="tag-add-row">
        <input
          type="text"
          class="editor-input"
          placeholder="タグを入力（例: 時短）"
          bind:value={tagInput}
          disabled={saving}
          onkeydown={handleTagKeydown}
        />
        <button
          type="button"
          class="inline-outline-btn"
          disabled={saving || tagInput.trim().length === 0}
          onclick={addTag}
        >
          追加
        </button>
      </div>
    </section>

    <div class="section-band section-band-bleed" aria-hidden="true"></div>

    <section class="editor-list-section" aria-label="材料の編集">
      <div class="editor-section-head">
        <h2 class="section-heading">材料</h2>
        <span class="section-sub-count">{ingredients.length}件</span>
      </div>

      {#each ingredients as item, index (item._key)}
        <div class="editor-item-row">
          <div class="editor-item-top">
            <input
              type="text"
              class="editor-input editor-input-grow"
              placeholder="材料名（例: 鶏もも肉）"
              aria-label={`材料${index + 1}の名前`}
              bind:value={item.name}
              disabled={saving}
            />
            <div class="item-order-actions">
              <button
                type="button"
                class="order-icon-btn"
                aria-label="上へ移動"
                disabled={saving || index === 0}
                onclick={() => moveIngredient(index, -1)}
              >
                <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <path d="M4 10l4-4 4 4" />
                </svg>
              </button>
              <button
                type="button"
                class="order-icon-btn"
                aria-label="下へ移動"
                disabled={saving || index === ingredients.length - 1}
                onclick={() => moveIngredient(index, 1)}
              >
                <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <path d="M4 6l4 4 4-4" />
                </svg>
              </button>
              <button
                type="button"
                class="order-icon-btn"
                aria-label="この材料を削除"
                disabled={saving}
                onclick={() => removeIngredient(index)}
              >
                <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true">
                  <path d="M4 4l8 8M12 4l-8 8" />
                </svg>
              </button>
            </div>
          </div>

          <div class="editor-ing-subgrid">
            <input
              type="text"
              class="editor-input editor-input-sm"
              inputmode="decimal"
              placeholder="分量"
              aria-label={`材料${index + 1}の分量`}
              bind:value={item.amountText}
              disabled={saving}
            />
            <input
              type="text"
              class="editor-input editor-input-sm"
              placeholder="単位（g・大さじ等）"
              aria-label={`材料${index + 1}の単位`}
              bind:value={item.unit}
              disabled={saving}
            />
          </div>

          <div class="editor-ing-subgrid">
            <input
              type="text"
              class="editor-input editor-input-sm"
              placeholder="下ごしらえメモ（任意）"
              aria-label={`材料${index + 1}の下ごしらえメモ`}
              bind:value={item.note}
              disabled={saving}
            />
            <input
              type="text"
              class="editor-input editor-input-sm"
              placeholder="グループ名（例: A 割り下）"
              aria-label={`材料${index + 1}のグループ`}
              bind:value={item.group}
              disabled={saving}
            />
          </div>
        </div>
      {/each}

      <button
        type="button"
        class="add-row-btn"
        disabled={saving}
        onclick={addIngredient}
      >
        <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
          <path d="M8 3v10M3 8h10" />
        </svg>
        材料を追加
      </button>
    </section>

    <div class="section-band section-band-bleed" aria-hidden="true"></div>

    <section class="editor-list-section" aria-label="作り方の編集">
      <div class="editor-section-head">
        <h2 class="section-heading">作り方</h2>
        <span class="section-sub-count">{steps.length}手順</span>
      </div>

      {#each steps as step, index (step._key)}
        <div class="editor-item-row">
          <div class="editor-step-head">
            <span class="editor-step-num">{index + 1}</span>
            <div class="item-order-actions">
              <button
                type="button"
                class="order-icon-btn"
                aria-label="手順を上へ移動"
                disabled={saving || index === 0}
                onclick={() => moveStep(index, -1)}
              >
                <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <path d="M4 10l4-4 4 4" />
                </svg>
              </button>
              <button
                type="button"
                class="order-icon-btn"
                aria-label="手順を下へ移動"
                disabled={saving || index === steps.length - 1}
                onclick={() => moveStep(index, 1)}
              >
                <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <path d="M4 6l4 4 4-4" />
                </svg>
              </button>
              <button
                type="button"
                class="order-icon-btn"
                aria-label="この手順を削除"
                disabled={saving}
                onclick={() => removeStep(index)}
              >
                <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true">
                  <path d="M4 4l8 8M12 4l-8 8" />
                </svg>
              </button>
            </div>
          </div>

          <textarea
            class="editor-textarea"
            rows="3"
            placeholder="手順の内容を入力してください"
            aria-label={`手順${index + 1}の本文`}
            bind:value={step.instruction}
            disabled={saving}
          ></textarea>

          <input
            type="text"
            class="editor-input editor-input-sm"
            placeholder="コツ・ポイント（任意）"
            aria-label={`手順${index + 1}のコツ`}
            bind:value={step.tip}
            disabled={saving}
          />
        </div>
      {/each}

      <button
        type="button"
        class="add-row-btn"
        disabled={saving}
        onclick={addStep}
      >
        <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
          <path d="M8 3v10M3 8h10" />
        </svg>
        手順を追加
      </button>
    </section>
  </form>
</div>
