import type {
  Ingredient,
  Recipe,
  RecipeStatus,
  RecipeStep,
  UpdateRecipeRequest,
} from './types';
import { MAX_COOK_TIME_MINUTES } from './types';

export interface EditableIngredientInput {
  name: string;
  amountText: string;
  unit: string;
  note: string;
  group: string;
}

export interface EditableStepInput {
  instruction: string;
  tip: string;
}

export interface EditorBaseline {
  title: string;
  summary: string;
  servings: number;
  cook_time_minutes: number | null;
  tags: string[];
  ingredients: Ingredient[];
  steps: RecipeStep[];
  cover_image: string | null;
  memo: string;
}

export interface EditorFormInput {
  title: string;
  summary: string;
  servingsText: string;
  cookTimeText: string;
  tags: readonly string[];
  tagInput: string;
  ingredients: readonly EditableIngredientInput[];
  steps: readonly EditableStepInput[];
  coverImage: string | null;
  memo: string;
}

export type BuildEditorPatchResult =
  | {
      ok: true;
      patch: UpdateRecipeRequest;
      hasChanges: boolean;
      resolvedTags: string[];
    }
  | {
      ok: false;
      error: string;
    };

export function isRecipePending(status: RecipeStatus): boolean {
  return status === 'processing' || status === 'enriching';
}

export function canEditRecipe(recipe: Pick<Recipe, 'status'> | null | undefined): boolean {
  return Boolean(recipe && !isRecipePending(recipe.status));
}

export function shouldCloseEditSession(
  currentSessionSeq: number,
  startedSessionSeq: number,
  currentEditingRecipeId: string | null,
  savedRecipeId: string,
): boolean {
  return currentSessionSeq === startedSessionSeq && currentEditingRecipeId === savedRecipeId;
}

export function normalizeTagValue(raw: string): string {
  return raw.trim().replace(/^#+/, '').trim();
}

export function mergePendingTag(tags: readonly string[], rawTagInput: string): string[] {
  const result: string[] = [];
  const seen = new Set<string>();

  for (const tag of tags) {
    const cleaned = tag.trim();
    if (cleaned && !seen.has(cleaned)) {
      seen.add(cleaned);
      result.push(cleaned);
    }
  }

  const pending = normalizeTagValue(rawTagInput);
  if (pending && !seen.has(pending)) {
    seen.add(pending);
    result.push(pending);
  }

  return result;
}

export function areTagsEqual(a: readonly string[], b: readonly string[]): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i += 1) {
    if (a[i].trim() !== b[i].trim()) return false;
  }
  return true;
}

export function normalizeIngredients(ingredients: readonly Ingredient[]): Ingredient[] {
  return ingredients
    .map((ing) => ({
      name: ing.name.trim(),
      amount: ing.amount ?? null,
      unit: (ing.unit ?? '').trim(),
      note: ing.note?.trim() || null,
      group: ing.group?.trim() || null,
    }))
    .filter((ing) => ing.name.length > 0);
}

export function areIngredientsEqual(
  a: readonly Ingredient[],
  b: readonly Ingredient[],
): boolean {
  const na = normalizeIngredients(a);
  const nb = normalizeIngredients(b);
  if (na.length !== nb.length) return false;
  for (let i = 0; i < na.length; i += 1) {
    const ia = na[i];
    const ib = nb[i];
    if (
      ia.name !== ib.name ||
      ia.amount !== ib.amount ||
      ia.unit !== ib.unit ||
      ia.note !== ib.note ||
      ia.group !== ib.group
    ) {
      return false;
    }
  }
  return true;
}

export function normalizeSteps(steps: readonly RecipeStep[]): RecipeStep[] {
  return steps
    .map((step) => ({
      order: 0,
      instruction: step.instruction.trim(),
      tip: step.tip?.trim() || null,
    }))
    .filter((step) => step.instruction.length > 0)
    .map((step, idx) => ({ ...step, order: idx + 1 }));
}

export function areStepsContentEqual(
  a: readonly RecipeStep[],
  b: readonly RecipeStep[],
): boolean {
  const normA = [...a]
    .sort((x, y) => x.order - y.order)
    .map((s) => ({ instruction: s.instruction.trim(), tip: s.tip?.trim() || null }))
    .filter((s) => s.instruction.length > 0);
  const normB = [...b]
    .sort((x, y) => x.order - y.order)
    .map((s) => ({ instruction: s.instruction.trim(), tip: s.tip?.trim() || null }))
    .filter((s) => s.instruction.length > 0);
  if (normA.length !== normB.length) return false;
  for (let i = 0; i < normA.length; i += 1) {
    if (normA[i].instruction !== normB[i].instruction || normA[i].tip !== normB[i].tip) {
      return false;
    }
  }
  return true;
}

export function areStepsEqual(
  a: readonly RecipeStep[],
  b: readonly RecipeStep[],
): boolean {
  const normA = [...a]
    .sort((x, y) => x.order - y.order)
    .map((s) => ({
      order: s.order,
      instruction: s.instruction.trim(),
      tip: s.tip?.trim() || null,
    }))
    .filter((s) => s.instruction.length > 0);
  const normB = [...b]
    .sort((x, y) => x.order - y.order)
    .map((s) => ({
      order: s.order,
      instruction: s.instruction.trim(),
      tip: s.tip?.trim() || null,
    }))
    .filter((s) => s.instruction.length > 0);
  if (normA.length !== normB.length) return false;
  for (let i = 0; i < normA.length; i += 1) {
    if (
      normA[i].order !== normB[i].order ||
      normA[i].instruction !== normB[i].instruction ||
      normA[i].tip !== normB[i].tip
    ) {
      return false;
    }
  }
  return true;
}

export function buildEditorPatch(
  form: EditorFormInput,
  baseline: EditorBaseline,
): BuildEditorPatchResult {
  const trimmedTitle = form.title.trim();
  if (!trimmedTitle) {
    return { ok: false, error: '料理名を入力してください。' };
  }

  const rawServings = String(form.servingsText ?? '').trim();
  const parsedServings = Number(rawServings);
  if (!rawServings || !Number.isFinite(parsedServings) || parsedServings <= 0) {
    return { ok: false, error: '基本人数は0より大きい数値を入力してください。' };
  }

  const rawCookTime = String(form.cookTimeText ?? '').trim();
  let parsedCookTime: number | null = null;
  if (rawCookTime.length > 0) {
    const num = Number(rawCookTime);
    if (
      !Number.isFinite(num) ||
      !Number.isInteger(num) ||
      num < 0 ||
      num > MAX_COOK_TIME_MINUTES
    ) {
      return { ok: false, error: '調理時間は0以上の有効な整数（分）で入力してください。' };
    }
    parsedCookTime = num;
  }

  const builtIngredients: Ingredient[] = [];
  for (let i = 0; i < form.ingredients.length; i += 1) {
    const row = form.ingredients[i];
    const name = row.name.trim();
    const amountRaw = String(row.amountText ?? '').trim();
    const unit = row.unit.trim();
    const note = row.note.trim();
    const group = row.group.trim();

    if (!name) {
      if (amountRaw || unit || note || group) {
        return {
          ok: false,
          error: `材料${i + 1}の材料名を入力してください（不要な場合は行を削除してください）。`,
        };
      }
      continue;
    }

    let amount: number | null = null;
    if (amountRaw.length > 0) {
      const parsedAmount = Number(amountRaw);
      if (!Number.isFinite(parsedAmount) || parsedAmount < 0) {
        return {
          ok: false,
          error: `材料「${name}」の分量は0以上の数値で入力してください。`,
        };
      }
      amount = parsedAmount;
    }

    builtIngredients.push({
      name,
      amount,
      unit,
      note: note || null,
      group: group || null,
    });
  }

  const builtSteps: RecipeStep[] = [];
  for (let i = 0; i < form.steps.length; i += 1) {
    const row = form.steps[i];
    const instruction = row.instruction.trim();
    const tip = row.tip.trim();

    if (!instruction) {
      if (tip) {
        return {
          ok: false,
          error: `手順${i + 1}の本文を入力してください（不要な場合は手順を削除してください）。`,
        };
      }
      continue;
    }

    builtSteps.push({
      order: builtSteps.length + 1,
      instruction,
      tip: tip || null,
    });
  }

  const resolvedTags = mergePendingTag(form.tags, form.tagInput);
  const trimmedSummary = form.summary.trim();

  const patch: UpdateRecipeRequest = {};
  if (trimmedTitle !== baseline.title) {
    patch.title = trimmedTitle;
  }
  if (trimmedSummary !== baseline.summary) {
    patch.summary = trimmedSummary;
  }
  if (parsedServings !== baseline.servings) {
    patch.servings = parsedServings;
  }
  if (parsedCookTime !== baseline.cook_time_minutes) {
    patch.cook_time_minutes = parsedCookTime;
  }
  if (!areTagsEqual(resolvedTags, baseline.tags)) {
    patch.tags = resolvedTags;
  }
  if (!areIngredientsEqual(baseline.ingredients, builtIngredients)) {
    patch.ingredients = builtIngredients;
  }
  if (!areStepsContentEqual(baseline.steps, builtSteps)) {
    patch.steps = builtSteps;
  }
  if (form.coverImage !== baseline.cover_image) {
    patch.cover_image = form.coverImage;
  }
  if (form.memo !== baseline.memo) {
    patch.memo = form.memo;
  }

  return {
    ok: true,
    patch,
    hasChanges: Object.keys(patch).length > 0,
    resolvedTags,
  };
}
