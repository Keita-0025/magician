import { describe, expect, it } from 'vitest';
import {
  areIngredientsEqual,
  areStepsEqual,
  buildEditorPatch,
  canEditRecipe,
  isRecipePending,
  mergePendingTag,
  shouldCloseEditSession,
  type EditorBaseline,
  type EditorFormInput,
} from './recipeEdit';

function makeBaseline(overrides: Partial<EditorBaseline> = {}): EditorBaseline {
  return {
    title: '照り焼きチキン',
    summary: '甘辛だれの定番おかず',
    servings: 2,
    cook_time_minutes: 15,
    tags: ['鶏肉', '定番'],
    ingredients: [
      { name: '鶏もも肉', amount: 300, unit: 'g', note: '一口大', group: 'メイン' },
      { name: '醤油', amount: 2, unit: '大さじ', note: null, group: 'たれ' },
    ],
    steps: [
      { order: 1, instruction: '皮目から焼く', tip: '弱火でじっくり' },
      { order: 2, instruction: 'たれを絡める', tip: null },
    ],
    cover_image: 'https://example.com/chicken.jpg',
    memo: '黒こしょうを少し振る',
    ...overrides,
  };
}

function makeFormFromBaseline(
  baseline: EditorBaseline,
  overrides: Partial<EditorFormInput> = {},
): EditorFormInput {
  return {
    title: baseline.title,
    summary: baseline.summary,
    servingsText: String(baseline.servings),
    cookTimeText: baseline.cook_time_minutes === null ? '' : String(baseline.cook_time_minutes),
    tags: [...baseline.tags],
    tagInput: '',
    ingredients: baseline.ingredients.map((item) => ({
      name: item.name,
      amountText: item.amount === null ? '' : String(item.amount),
      unit: item.unit,
      note: item.note ?? '',
      group: item.group ?? '',
    })),
    steps: baseline.steps.map((step) => ({
      instruction: step.instruction,
      tip: step.tip ?? '',
    })),
    coverImage: baseline.cover_image,
    memo: baseline.memo,
    ...overrides,
  };
}

describe('recipeEdit helpers', () => {
  it('blocks editing for processing and enriching statuses while allowing ready and failed (Major 1)', () => {
    expect(isRecipePending('processing')).toBe(true);
    expect(isRecipePending('enriching')).toBe(true);
    expect(isRecipePending('ready')).toBe(false);
    expect(isRecipePending('failed')).toBe(false);

    expect(canEditRecipe({ status: 'processing' })).toBe(false);
    expect(canEditRecipe({ status: 'enriching' })).toBe(false);
    expect(canEditRecipe({ status: 'ready' })).toBe(true);
    expect(canEditRecipe({ status: 'failed' })).toBe(true);
    expect(canEditRecipe(null)).toBe(false);
  });

  it('compares ingredients and steps structurally after normalization (Major 2)', () => {
    expect(
      areIngredientsEqual(
        [{ name: '鶏もも肉', amount: 300, unit: 'g', note: null, group: null }],
        [{ name: '  鶏もも肉  ', amount: 300, unit: 'g ', note: '', group: '  ' }],
      ),
    ).toBe(true);

    expect(
      areIngredientsEqual(
        [{ name: '鶏もも肉', amount: 300, unit: 'g', note: null, group: null }],
        [{ name: '鶏もも肉', amount: 350, unit: 'g', note: null, group: null }],
      ),
    ).toBe(false);

    expect(
      areStepsEqual(
        [
          { order: 2, instruction: '絡める', tip: null },
          { order: 1, instruction: '焼く', tip: '弱火' },
        ],
        [
          { order: 1, instruction: ' 焼く ', tip: '弱火 ' },
          { order: 2, instruction: '絡める', tip: '' },
        ],
      ),
    ).toBe(true);

    expect(
      areStepsEqual(
        [{ order: 1, instruction: '焼く', tip: null }],
        [{ order: 1, instruction: '焼く', tip: '強火で' }],
      ),
    ).toBe(false);
  });

  it('sends only changed fields so title/cover edits omit ingredients and steps (Major 2)', () => {
    const baseline = makeBaseline();
    const form = makeFormFromBaseline(baseline, {
      title: '  極上照り焼きチキン  ',
      coverImage: 'data:image/jpeg;base64,AAAA',
    });

    const result = buildEditorPatch(form, baseline);
    expect(result.ok).toBe(true);
    if (!result.ok) return;
    expect(result.hasChanges).toBe(true);
    expect(result.patch).toEqual({
      title: '極上照り焼きチキン',
      cover_image: 'data:image/jpeg;base64,AAAA',
    });
    expect('ingredients' in result.patch).toBe(false);
    expect('steps' in result.patch).toBe(false);

    // Non-sequential / 0-based step orders must still omit steps when steps were not edited.
    const nonSeqBaseline = makeBaseline({
      steps: [
        { order: 0, instruction: '下味をつける', tip: null },
        { order: 3, instruction: 'フライパンで焼く', tip: '中火' },
      ],
    });
    const nonSeqResult = buildEditorPatch(
      makeFormFromBaseline(nonSeqBaseline, { title: 'タイトルのみ変更' }),
      nonSeqBaseline,
    );
    expect(nonSeqResult.ok).toBe(true);
    if (nonSeqResult.ok) {
      expect(nonSeqResult.patch).toEqual({ title: 'タイトルのみ変更' });
      expect('steps' in nonSeqResult.patch).toBe(false);
    }

    // areStepsEqual must be symmetric even on unsorted arrays.
    const unsorted = [
      { order: 2, instruction: 'B', tip: null },
      { order: 1, instruction: 'A', tip: 'tip' },
    ];
    expect(areStepsEqual(unsorted, unsorted)).toBe(true);
  });

  it('reports hasChanges=false when form matches baseline and includes carried-over memo when dirty (Minor 1)', () => {
    const baseline = makeBaseline();
    const unchanged = buildEditorPatch(makeFormFromBaseline(baseline), baseline);
    expect(unchanged.ok).toBe(true);
    if (unchanged.ok) {
      expect(unchanged.hasChanges).toBe(false);
      expect(unchanged.patch).toEqual({});
    }

    const withMemo = buildEditorPatch(
      makeFormFromBaseline(baseline, { memo: '次回はみりんを少し多めに' }),
      baseline,
    );
    expect(withMemo.ok).toBe(true);
    if (withMemo.ok) {
      expect(withMemo.hasChanges).toBe(true);
      expect(withMemo.patch).toEqual({ memo: '次回はみりんを少し多めに' });
    }
  });

  it('rejects partial ingredient and step rows while still skipping fully blank rows (Minor 2)', () => {
    const baseline = makeBaseline();

    const partialIngredient = buildEditorPatch(
      makeFormFromBaseline(baseline, {
        ingredients: [
          ...makeFormFromBaseline(baseline).ingredients,
          { name: '   ', amountText: '200', unit: 'g', note: '', group: '' },
        ],
      }),
      baseline,
    );
    expect(partialIngredient.ok).toBe(false);
    if (!partialIngredient.ok) {
      expect(partialIngredient.error).toContain('材料3の材料名を入力してください');
    }

    const partialStep = buildEditorPatch(
      makeFormFromBaseline(baseline, {
        steps: [
          ...makeFormFromBaseline(baseline).steps,
          { instruction: '   ', tip: '焦がさないように注意' },
        ],
      }),
      baseline,
    );
    expect(partialStep.ok).toBe(false);
    if (!partialStep.ok) {
      expect(partialStep.error).toContain('手順3の本文を入力してください');
    }

    const fullyBlankRows = buildEditorPatch(
      makeFormFromBaseline(baseline, {
        ingredients: [
          ...makeFormFromBaseline(baseline).ingredients,
          { name: '', amountText: '', unit: '', note: '', group: '' },
        ],
        steps: [...makeFormFromBaseline(baseline).steps, { instruction: '  ', tip: ' ' }],
      }),
      baseline,
    );
    expect(fullyBlankRows.ok).toBe(true);
    if (fullyBlankRows.ok) {
      expect(fullyBlankRows.hasChanges).toBe(false);
    }
  });

  it('auto-adds uncommitted tag input on save and deduplicates cleanly (Minor 2)', () => {
    expect(mergePendingTag(['鶏肉'], ' #時短 ')).toEqual(['鶏肉', '時短']);
    expect(mergePendingTag(['鶏肉', '時短'], '#時短')).toEqual(['鶏肉', '時短']);

    const baseline = makeBaseline();
    const result = buildEditorPatch(
      makeFormFromBaseline(baseline, { tagInput: '  #作り置き  ' }),
      baseline,
    );
    expect(result.ok).toBe(true);
    if (!result.ok) return;
    expect(result.hasChanges).toBe(true);
    expect(result.resolvedTags).toEqual(['鶏肉', '定番', '作り置き']);
    expect(result.patch).toEqual({ tags: ['鶏肉', '定番', '作り置き'] });
  });

  it('closes edit mode only when both session sequence and recipe ID still match (Major 5)', () => {
    expect(shouldCloseEditSession(3, 3, 'rec-a', 'rec-a')).toBe(true);
    // Switched to editing recipe B while recipe A was saving
    expect(shouldCloseEditSession(4, 3, 'rec-b', 'rec-a')).toBe(false);
    // Navigated away and later re-entered edit mode for the same recipe A
    expect(shouldCloseEditSession(5, 3, 'rec-a', 'rec-a')).toBe(false);
    // Already exited edit mode
    expect(shouldCloseEditSession(4, 3, null, 'rec-a')).toBe(false);
  });
});
