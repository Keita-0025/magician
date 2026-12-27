import type { FilterOptions, Recipe, TagCount } from './types';

function normalizeText(value: string): string {
  return value.trim().toLocaleLowerCase();
}

export function filterRecipes(
  recipes: readonly Recipe[],
  options: FilterOptions,
): Recipe[] {
  const tokens = normalizeText(options.query)
    .split(/[\s\u3000]+/)
    .filter(Boolean);
  const activeTag = options.tag ? normalizeText(options.tag) : null;

  return recipes.filter((recipe) => {
    if (options.favoritesOnly && !recipe.is_favorite) {
      return false;
    }

    if (activeTag) {
      const hasTag = recipe.tags.some((t) => normalizeText(t) === activeTag);
      if (!hasTag) {
        return false;
      }
    }

    if (tokens.length === 0) {
      return true;
    }

    const haystack = [
      recipe.title,
      recipe.summary,
      ...recipe.tags,
      ...recipe.ingredients.map((item) => item.name),
    ]
      .join(' ')
      .toLocaleLowerCase();

    return tokens.every((token) => haystack.includes(token));
  });
}

export function extractTags(recipes: readonly Recipe[]): TagCount[] {
  const counts = new Map<string, number>();

  for (const recipe of recipes) {
    const seenInRecipe = new Set<string>();
    for (const rawTag of recipe.tags) {
      const tag = rawTag.trim();
      if (!tag || seenInRecipe.has(tag)) {
        continue;
      }
      seenInRecipe.add(tag);
      counts.set(tag, (counts.get(tag) ?? 0) + 1);
    }
  }

  return Array.from(counts.entries())
    .map(([tag, count]) => ({ tag, count }))
    .sort((a, b) => b.count - a.count || a.tag.localeCompare(b.tag, 'ja'));
}
