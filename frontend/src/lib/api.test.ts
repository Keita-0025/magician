import { afterEach, describe, expect, it, vi } from 'vitest';
import { ApiError, buildHeaders, fetchRecipe, fetchRecipes } from './api';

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
});
