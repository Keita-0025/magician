import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  ApiError,
  SESSION_TOKEN_STORAGE_KEY,
  buildHeaders,
  clearSessionToken,
  fetchAuthStatus,
  fetchRecipe,
  fetchRecipes,
  getSessionToken,
  ingestRecipe,
  loginWithPasscode,
  setSessionToken,
  updateRecipe,
} from './api';

function createMemoryStorage(): Storage {
  const store = new Map<string, string>();
  return {
    get length() {
      return store.size;
    },
    clear() {
      store.clear();
    },
    getItem(key: string) {
      return store.has(key) ? (store.get(key) ?? null) : null;
    },
    key(index: number) {
      return Array.from(store.keys())[index] ?? null;
    },
    removeItem(key: string) {
      store.delete(key);
    },
    setItem(key: string, value: string) {
      store.set(key, String(value));
    },
  };
}

describe('api', () => {
  let memoryStorage: Storage;

  beforeEach(() => {
    memoryStorage = createMemoryStorage();
    vi.stubGlobal('localStorage', memoryStorage);
  });

  afterEach(() => {
    vi.unstubAllEnvs();
    vi.unstubAllGlobals();
  });

  it('stores, reads, and clears session token in localStorage and builds Authorization header', () => {
    vi.stubEnv('VITE_OWNER_ID', '');
    expect(getSessionToken()).toBe('');
    expect(buildHeaders(false)).toEqual({ Accept: 'application/json' });

    setSessionToken('  v1.1893456000.0123456789abcdef0123456789abcdef.sig  ');
    expect(memoryStorage.getItem(SESSION_TOKEN_STORAGE_KEY)).toBe(
      'v1.1893456000.0123456789abcdef0123456789abcdef.sig',
    );
    expect(getSessionToken()).toBe('v1.1893456000.0123456789abcdef0123456789abcdef.sig');

    vi.stubEnv('VITE_OWNER_ID', 'owner-1');
    expect(buildHeaders(true)).toEqual({
      Accept: 'application/json',
      'Content-Type': 'application/json',
      'X-Owner-Id': 'owner-1',
      Authorization: 'Bearer v1.1893456000.0123456789abcdef0123456789abcdef.sig',
    });

    expect(buildHeaders(true, { includeAuth: false })).toEqual({
      Accept: 'application/json',
      'Content-Type': 'application/json',
      'X-Owner-Id': 'owner-1',
    });

    clearSessionToken();
    expect(getSessionToken()).toBe('');
    expect(memoryStorage.getItem(SESSION_TOKEN_STORAGE_KEY)).toBeNull();
  });

  it('sends Authorization header from localStorage and updated_since query parameter on fetchRecipes', async () => {
    vi.stubEnv('VITE_API_BASE_URL', 'https://api.example.com/');
    setSessionToken('v1.1893456000.nonce.sig');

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
    expect((init.headers as Record<string, string>).Authorization).toBe(
      'Bearer v1.1893456000.nonce.sig',
    );
  });

  it('fetches auth status and logs in with passcode without forwarding stale Authorization header', async () => {
    setSessionToken('stale-token');

    const mockFetch = vi.fn(async (input: string) => {
      if (input === '/api/auth/status') {
        return new Response(JSON.stringify({ auth_required: true, authenticated: false }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }
      if (input === '/api/auth/login') {
        return new Response(
          JSON.stringify({
            auth_required: true,
            token: 'v1.1893456000.abc.def',
            expires_at: '2027-01-27T00:00:00Z',
          }),
          {
            status: 200,
            headers: { 'content-type': 'application/json' },
          },
        );
      }
      return new Response('not found', { status: 404 });
    });
    vi.stubGlobal('fetch', mockFetch);

    const status = await fetchAuthStatus();
    expect(status).toEqual({ auth_required: true, authenticated: false });

    const login = await loginWithPasscode('my-passcode');
    expect(login.token).toBe('v1.1893456000.abc.def');

    const calls = mockFetch.mock.calls as unknown as Array<[string, RequestInit]>;
    expect((calls[0][1].headers as Record<string, string>).Authorization).toBe(
      'Bearer stale-token',
    );
    expect((calls[1][1].headers as Record<string, string>).Authorization).toBeUndefined();
    expect(JSON.parse(String(calls[1][1].body))).toEqual({ passcode: 'my-passcode' });
  });

  it('throws ApiError with HTTP status code and Retry-After seconds on 404 and 429 responses', async () => {
    const mockFetch = vi
      .fn()
      .mockResolvedValueOnce(new Response('not found', { status: 404 }))
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ error: 'too many failed login attempts' }), {
          status: 429,
          headers: {
            'content-type': 'application/json',
            'retry-after': '840',
          },
        }),
      );
    vi.stubGlobal('fetch', mockFetch);

    const err404 = await fetchRecipe('missing-id').catch((e: unknown) => e);
    expect(err404).toBeInstanceOf(ApiError);
    expect(err404).toMatchObject({
      name: 'ApiError',
      status: 404,
      retryAfterSeconds: null,
    });

    const err429 = await loginWithPasscode('wrong').catch((e: unknown) => e);
    expect(err429).toBeInstanceOf(ApiError);
    expect(err429).toMatchObject({
      name: 'ApiError',
      status: 429,
      retryAfterSeconds: 840,
    });
  });

  it('sends cover_image in ingestRecipe and explicit null cover_image in updateRecipe', async () => {
    const mockFetch = vi.fn(async (input: string) => {
      if (input === '/api/recipes/ingest') {
        return new Response(JSON.stringify({ id: 'r-1', cover_image: null }), {
          status: 202,
          headers: { 'content-type': 'application/json' },
        });
      }
      return new Response(JSON.stringify({ id: 'r-1', cover_image: null }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      });
    });
    vi.stubGlobal('fetch', mockFetch);

    const cover = 'data:image/jpeg;base64,AAAA';
    const ingestResult = await ingestRecipe({
      caption: '特製ハンバーグ',
      image_base64: 'AAAA',
      image_mime_type: 'image/jpeg',
      cover_image: cover,
    });
    expect(ingestResult.duplicate).toBe(false);
    expect(ingestResult.recipe.id).toBe('r-1');
    await updateRecipe('r-1', { title: 'ハンバーグ改', cover_image: null });

    const calls = mockFetch.mock.calls as unknown as Array<[string, RequestInit]>;
    expect(calls).toHaveLength(2);
    expect(calls[0][0]).toBe('/api/recipes/ingest');
    expect(JSON.parse(String(calls[0][1].body))).toMatchObject({
      caption: '特製ハンバーグ',
      cover_image: cover,
    });
    expect(calls[1][0]).toBe('/api/recipes/r-1');
    expect(calls[1][1].method).toBe('PATCH');
    expect(JSON.parse(String(calls[1][1].body))).toEqual({
      title: 'ハンバーグ改',
      cover_image: null,
    });
  });

  it('detects duplicate ingest responses via X-Recipe-Duplicate header or HTTP 200 status', async () => {
    const existing = { id: 'r-dup', title: '既存レシピ', status: 'ready' };
    const mockFetch = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(JSON.stringify(existing), {
          status: 200,
          headers: {
            'content-type': 'application/json',
            'x-recipe-duplicate': 'true',
          },
        }),
      )
      .mockResolvedValueOnce(
        new Response(JSON.stringify(existing), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
      )
      .mockResolvedValueOnce(
        new Response(JSON.stringify(existing), {
          status: 200,
          headers: {
            'content-type': 'application/json',
            'x-recipe-duplicate': '   ',
          },
        }),
      )
      .mockResolvedValueOnce(
        new Response(JSON.stringify(existing), {
          status: 202,
          headers: { 'content-type': 'application/json' },
        }),
      );
    vi.stubGlobal('fetch', mockFetch);

    const withHeader = await ingestRecipe({ source_url: 'https://www.instagram.com/reel/ABC/' });
    expect(withHeader).toEqual({ recipe: existing, duplicate: true });

    const status200Fallback = await ingestRecipe({
      source_url: 'https://www.instagram.com/reel/ABC/',
    });
    expect(status200Fallback).toEqual({ recipe: existing, duplicate: true });

    const emptyHeaderFallback = await ingestRecipe({
      source_url: 'https://www.instagram.com/reel/ABC/',
    });
    expect(emptyHeaderFallback).toEqual({ recipe: existing, duplicate: true });

    const created = await ingestRecipe({ source_url: 'https://www.instagram.com/reel/NEW/' });
    expect(created).toEqual({ recipe: existing, duplicate: false });
  });

  it('falls back to in-memory session token when localStorage throws and rejects malformed login payloads', async () => {
    vi.stubGlobal('localStorage', {
      get length() {
        return 0;
      },
      clear() {},
      getItem() {
        throw new Error('SecurityError');
      },
      key() {
        return null;
      },
      removeItem() {
        throw new Error('SecurityError');
      },
      setItem() {
        throw new Error('QuotaExceededError');
      },
    } as Storage);

    setSessionToken('v1.1893456000.fallback.sig');
    expect(getSessionToken()).toBe('v1.1893456000.fallback.sig');
    expect(buildHeaders(false).Authorization).toBe('Bearer v1.1893456000.fallback.sig');

    clearSessionToken();
    expect(getSessionToken()).toBe('');

    vi.stubGlobal(
      'fetch',
      vi.fn(async () =>
        new Response(JSON.stringify({ auth_required: true, token: null }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
      ),
    );
    await expect(loginWithPasscode('pass')).rejects.toBeInstanceOf(ApiError);
  });
});
