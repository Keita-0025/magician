import { describe, expect, it } from 'vitest';
import { DEMO_RECIPES } from './demoData';
import { extractTags, filterRecipes } from './filter';
import type { Recipe } from './types';

function makeRecipe(overrides: Partial<Recipe>): Recipe {
  return {
    ...DEMO_RECIPES[0],
    id: 'test-id',
    title: 'Test Dish',
    summary: 'Quick dish',
    tags: [],
    ingredients: [],
    is_favorite: false,
    ...overrides,
  };
}

describe('filterRecipes', () => {
  it('searches across title, summary, tags, and ingredient names case-insensitively', () => {
    const sample = [
      makeRecipe({
        id: '1',
        title: 'Teriyaki Chicken',
        summary: 'Juicy glaze',
        tags: ['Dinner'],
        ingredients: [{ name: 'Soy Sauce', amount: 2, unit: '大さじ', note: null, group: null }],
      }),
      makeRecipe({
        id: '2',
        title: 'ペペロンチーノ',
        summary: 'にんにく香るパスタ',
        tags: ['パスタ'],
        ingredients: [{ name: '鷹の爪', amount: 1, unit: '本', note: null, group: null }],
      }),
    ];

    expect(
      filterRecipes(sample, { query: 'TERIYAKI', tag: null, favoritesOnly: false }).map((r) => r.id),
    ).toEqual(['1']);
    expect(
      filterRecipes(sample, { query: 'soy sauce', tag: null, favoritesOnly: false }).map((r) => r.id),
    ).toEqual(['1']);
    expect(
      filterRecipes(sample, { query: '鷹の爪', tag: null, favoritesOnly: false }).map((r) => r.id),
    ).toEqual(['2']);
    expect(
      filterRecipes(sample, { query: 'にんにく パスタ', tag: null, favoritesOnly: false }).map((r) => r.id),
    ).toEqual(['2']);
  });

  it('filters by favorite status and tag together', () => {
    const favorites = filterRecipes(DEMO_RECIPES, {
      query: '',
      tag: '鶏肉',
      favoritesOnly: true,
    });
    expect(favorites.length).toBe(2);
    expect(favorites.every((r) => r.is_favorite && r.tags.includes('鶏肉'))).toBe(true);

    const nonFavTag = filterRecipes(DEMO_RECIPES, {
      query: '',
      tag: 'パスタ',
      favoritesOnly: true,
    });
    expect(nonFavTag).toEqual([]);
  });
});

describe('extractTags', () => {
  it('sorts tags by count descending then Japanese name ascending and deduplicates per recipe', () => {
    const list = [
      makeRecipe({ id: '1', tags: ['定番', '定番', '鶏肉'] }),
      makeRecipe({ id: '2', tags: ['定番', '時短'] }),
      makeRecipe({ id: '3', tags: ['時短', 'あえ物'] }),
    ];

    expect(extractTags(list)).toEqual([
      { tag: '時短', count: 2 },
      { tag: '定番', count: 2 },
      { tag: 'あえ物', count: 1 },
      { tag: '鶏肉', count: 1 },
    ]);
  });
});
