import { render } from 'svelte/server';
import { describe, expect, it, vi } from 'vitest';
import type { Recipe } from '../lib/types';
import RecipeDetail from './RecipeDetail.svelte';

const SAMPLE_COVER_IMAGE = 'data:image/jpeg;base64,/9j/4AAQSkZJRgABAQAAAQABAAD/';

function makeRecipe(overrides: Partial<Recipe> = {}): Recipe {
  return {
    id: 'rec-hero-1',
    owner_id: 'owner-1',
    title: '皮パリ極上照り焼きチキン',
    summary: '甘辛だれが絡む定番チキン',
    servings: 2,
    cook_time_minutes: 15,
    tags: ['鶏肉', '時短'],
    ingredients: [{ name: '鶏もも肉', amount: 300, unit: 'g', note: null, group: null }],
    steps: [{ order: 1, instruction: '皮目からじっくり焼く。', tip: null }],
    source_url: 'https://www.instagram.com/reel/ABC123/',
    source_author: '@chef_demo',
    cover_image: SAMPLE_COVER_IMAGE,
    is_generated_recipe: false,
    is_favorite: false,
    memo: '',
    status: 'ready',
    error_message: null,
    created_at: '2026-12-20T09:00:00Z',
    updated_at: '2026-12-27T11:30:00Z',
    ...overrides,
  };
}

function renderDetail(recipe: Recipe): string {
  const { body } = render(RecipeDetail, {
    props: {
      recipe,
      checklist: {
        recipeId: recipe.id,
        checkedIngredients: [],
        completedSteps: [],
      },
      onBack: vi.fn(),
      onEdit: vi.fn(),
      onToggleFavorite: vi.fn(),
      onSaveMemo: vi.fn(async () => true),
      onDelete: vi.fn(async () => {}),
      onToggleIngredient: vi.fn(),
      onResetIngredients: vi.fn(),
      onToggleStep: vi.fn(),
      onResetSteps: vi.fn(),
      onNotify: vi.fn(),
    },
  });
  return body;
}

function extractHeroMediaHtml(html: string): string | null {
  const match = html.match(/<div class="hero-media">([\s\S]*?)<\/div>/);
  return match ? match[1] : null;
}

function stripSvelteComments(fragment: string): string {
  return fragment.replace(/<!--[\s\S]*?-->/g, '').trim();
}

describe('RecipeDetail hero photo and source link', () => {
  it('removes .hero-source-overlay and wraps hero photo cleanly in a.hero-media-link for https and http source_url', () => {
    for (const url of [
      'https://www.instagram.com/reel/ABC123/',
      'http://example.com/recipe/123',
    ]) {
      const html = renderDetail(makeRecipe({ source_url: url }));

      expect(html).not.toContain('hero-source-overlay');
      expect(html).not.toContain('source-text-link');

      const heroInner = extractHeroMediaHtml(html);
      expect(heroInner).not.toBeNull();
      const cleaned = stripSvelteComments(heroInner!);

      const anchorMatch = cleaned.match(/^<a\b([^>]*)>([\s\S]*)<\/a>$/);
      expect(anchorMatch).not.toBeNull();
      const [, anchorAttrs, anchorContent] = anchorMatch!;

      expect(anchorAttrs).toContain(`href="${url}"`);
      expect(anchorAttrs).toContain('target="_blank"');
      expect(anchorAttrs).toContain('rel="noopener noreferrer"');
      expect(anchorAttrs).toContain('class="hero-media-link"');
      expect(anchorAttrs).toContain('aria-label="元の動画を見る"');

      // Link body must contain ONLY the bare hero <img> (no play SVG, no overlay text).
      const innerOnly = stripSvelteComments(anchorContent);
      expect(innerOnly).toMatch(/^<img\b[^>]*>$/);
      expect(innerOnly).not.toContain('<svg');
      expect(innerOnly).not.toContain('<span');
      expect(innerOnly).toContain(`src="${SAMPLE_COVER_IMAGE}"`);
      expect(innerOnly).toContain('alt=""');
      expect(innerOnly).toContain('class="hero-photo"');
    }
  });

  it('renders static hero image with recipe title alt when source_url is absent or unsafe', () => {
    for (const source_url of [null, 'javascript:alert(1)', 'data:text/html,boom']) {
      const html = renderDetail(makeRecipe({ source_url }));

      expect(html).not.toContain('hero-source-overlay');
      expect(html).not.toContain('hero-media-link');
      expect(html).not.toContain('source-text-link');
      expect(html).not.toContain('href="javascript:');
      expect(html).not.toContain('href="data:');

      const heroInner = extractHeroMediaHtml(html);
      expect(heroInner).not.toBeNull();
      const cleaned = stripSvelteComments(heroInner!);
      expect(cleaned).toMatch(/^<img\b[^>]*>$/);
      expect(cleaned).toContain(`src="${SAMPLE_COVER_IMAGE}"`);
      expect(cleaned).toContain('alt="皮パリ極上照り焼きチキン"');
      expect(cleaned).toContain('class="hero-photo"');

      // Unsafe/missing source_url still keeps static author attribution under title.
      expect(html).toContain('class="source-static"');
      expect(html).toContain('出典: @chef_demo');
    }
  });

  it('keeps fallback .source-text-link under title when cover_image is absent or invalid', () => {
    for (const cover_image of [
      null,
      'javascript:alert(1)',
      'data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=',
    ]) {
      const withAuthor = renderDetail(makeRecipe({ cover_image }));
      expect(withAuthor).not.toContain('hero-media');
      expect(withAuthor).not.toContain('hero-source-overlay');
      expect(withAuthor).not.toContain('hero-media-link');
      expect(withAuthor).toContain('class="source-text-link"');
      expect(withAuthor).toContain('href="https://www.instagram.com/reel/ABC123/"');
      expect(withAuthor).toContain('@chef_demo の元動画を見る');
    }

    const withoutAuthor = renderDetail(
      makeRecipe({ cover_image: null, source_author: null }),
    );
    expect(withoutAuthor).toContain('class="source-text-link"');
    expect(withoutAuthor).toContain('元動画を見る');
  });
});
