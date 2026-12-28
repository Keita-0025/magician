import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  ApiError,
  buildHeaders,
  fetchRecipe,
  fetchRecipes,
  ingestRecipe,
  updateRecipe,
} from './api';
import { DEMO_RECIPES } from './demoData';

describe('api', () => {
  afterEach(() => {
    vi.unstubAllEnvs();
    vi.unstubAllGlobals();
  });

  it('includes Authorization Bearer header only when VITE_API_AUTH_TOKEN is non-empty', () => {
    vi.stubEnv('VITE_API_AUTH_TOKEN', '');
    vi.stubEnv('VITE_OWNER_ID', '');
    expect(buildHeaders(false)).toEqual({ Accept: 'application/json' });

    vi.stubEnv('VITE_API_AUTH_TOKEN', '  secret-token-123  ');
    vi.stubEnv('VITE_OWNER_ID', 'owner-1');
    expect(buildHeaders(true)).toEqual({
      Accept: 'application/json',
      'Content-Type': 'application/json',
      'X-Owner-Id': 'owner-1',
      Authorization: 'Bearer secret-token-123',
    });
  });

  it('sends Authorization header and updated_since query parameter on fetchRecipes', async () => {
    vi.stubEnv('VITE_API_BASE_URL', 'https://api.example.com/');
    vi.stubEnv('VITE_API_AUTH_TOKEN', 'tok-xyz');

    const mockFetch = vi.fn(async () =>
      new Response(JSON.stringify({ recipes: [], server_time: '2026-12-27T00:00:00Z' }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      }),
    );
    vi.stubGlobal('fetch', mockFetch);

    const res = await fetchRecipes('2026-12-26T12:00:00Z');
    expect(res.server_time).toBe('2026-12-27T00:00:00Z');
    expect(mockFetch).toHaveBeenCalledTimes(1);
    const calls = mockFetch.mock.calls as unknown as Array<[string, RequestInit]>;
    const [url, init] = calls[0];
    expect(url).toBe(
      'https://api.example.com/api/recipes?updated_since=2026-12-26T12%3A00%3A00Z',
    );
    expect((init.headers as Record<string, string>).Authorization).toBe('Bearer tok-xyz');
  });

  it('throws ApiError with HTTP status code on 404 responses', async () => {
    const mockFetch = vi.fn(async () => new Response('not found', { status: 404 }));
    vi.stubGlobal('fetch', mockFetch);

    await expect(fetchRecipe('missing-id')).rejects.toMatchObject({
      name: 'ApiError',
      status: 404,
    });
    await expect(fetchRecipe('missing-id')).rejects.toBeInstanceOf(ApiError);
  });

  it('sends and receives cover_image on ingestRecipe', async () => {
    const coverDataUrl = 'data:image/webp;base64,UklGRh4AAABXRUJQ';
    const responseRecipe = {
      ...DEMO_RECIPES[0],
      id: 'ingested-1',
      owner_id: 'owner-1',
      cover_image: coverDataUrl,
    };
    const mockFetch = vi.fn(async () =>
      new Response(JSON.stringify(responseRecipe), {
        status: 202,
        headers: { 'content-type': 'application/json' },
      }),
    );
    vi.stubGlobal('fetch', mockFetch);

    const created = await ingestRecipe({
      caption: '特製照り焼きチキン',
      cover_image: coverDataUrl,
    });

    expect(created.cover_image).toBe(coverDataUrl);
    const calls = mockFetch.mock.calls as unknown as Array<[string, RequestInit]>;
    expect(calls[0][0]).toBe('/api/recipes/ingest');
    expect(calls[0][1].method).toBe('POST');
    expect(JSON.parse(String(calls[0][1].body))).toEqual({
      caption: '特製照り焼きチキン',
      cover_image: coverDataUrl,
    });
  });

  it('sends and receives cover_image (including explicit null to clear) on updateRecipe', async () => {
    const coverUrl = 'https://cdn.example.com/cover.webp';
    const mockFetch = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ ...DEMO_RECIPES[0], id: 'r-1', cover_image: coverUrl }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
      )
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ ...DEMO_RECIPES[0], id: 'r-1', cover_image: null }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
      );
    vi.stubGlobal('fetch', mockFetch);

    const updated = await updateRecipe('r-1', { title: '更新タイトル', cover_image: coverUrl });
    expect(updated.cover_image).toBe(coverUrl);

    const cleared = await updateRecipe('r-1', { cover_image: null });
    expect(cleared.cover_image).toBeNull();

    const calls = mockFetch.mock.calls as unknown as Array<[string, RequestInit]>;
    expect(calls[0][0]).toBe('/api/recipes/r-1');
    expect(calls[0][1].method).toBe('PATCH');
    expect(JSON.parse(String(calls[0][1].body))).toEqual({
      title: '更新タイトル',
      cover_image: coverUrl,
    });
    expect(JSON.parse(String(calls[1][1].body))).toEqual({
      cover_image: null,
    });
  });
});
