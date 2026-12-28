import type {
  IngestRecipeRequest,
  Recipe,
  RecipeListResponse,
  UpdateRecipeRequest,
} from './types';

export const SESSION_TOKEN_STORAGE_KEY = 'magician_session_token';

export interface AuthStatusResponse {
  auth_required: boolean;
  authenticated: boolean;
}

export interface LoginResponse {
  auth_required: boolean;
  token: string | null;
  expires_at: string | null;
}

export class ApiError extends Error {
  readonly status: number;
  readonly retryAfterSeconds: number | null;

  constructor(message: string, status: number, retryAfterSeconds: number | null = null) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
    this.retryAfterSeconds = retryAfterSeconds;
  }
}

let fallbackSessionToken = '';

function getLocalStorageSafe(): Storage | null {
  try {
    if (typeof globalThis.localStorage === 'undefined') {
      return null;
    }
    return globalThis.localStorage;
  } catch {
    return null;
  }
}

export function getSessionToken(): string {
  const storage = getLocalStorageSafe();
  if (storage) {
    try {
      const stored = storage.getItem(SESSION_TOKEN_STORAGE_KEY)?.trim() || '';
      if (stored) {
        return stored;
      }
    } catch {
      // Fall through to in-memory fallback token.
    }
  }
  return fallbackSessionToken;
}

export function setSessionToken(token: string): void {
  const trimmed = token.trim();
  if (!trimmed) {
    clearSessionToken();
    return;
  }

  const storage = getLocalStorageSafe();
  if (storage) {
    try {
      storage.setItem(SESSION_TOKEN_STORAGE_KEY, trimmed);
      fallbackSessionToken = '';
      return;
    } catch {
      // Fall back to in-memory token when localStorage is unavailable or full.
    }
  }
  fallbackSessionToken = trimmed;
}

export function clearSessionToken(): void {
  fallbackSessionToken = '';
  const storage = getLocalStorageSafe();
  if (!storage) return;
  try {
    storage.removeItem(SESSION_TOKEN_STORAGE_KEY);
  } catch {
    // Ignore storage access errors.
  }
}

function normalizeBaseUrl(raw?: string): string {
  if (!raw) return '';
  return raw.trim().replace(/\/+$/, '');
}

function getApiBase(): string {
  return normalizeBaseUrl(import.meta.env.VITE_API_BASE_URL);
}

function getOwnerId(): string {
  return import.meta.env.VITE_OWNER_ID?.trim() || '';
}

export function buildHeaders(
  hasJsonBody: boolean,
  options: { includeAuth?: boolean } = {},
): Record<string, string> {
  const headers: Record<string, string> = {
    Accept: 'application/json',
  };
  if (hasJsonBody) {
    headers['Content-Type'] = 'application/json';
  }
  const ownerId = getOwnerId();
  if (ownerId) {
    headers['X-Owner-Id'] = ownerId;
  }
  if (options.includeAuth !== false) {
    const sessionToken = getSessionToken();
    if (sessionToken) {
      headers['Authorization'] = `Bearer ${sessionToken}`;
    }
  }
  return headers;
}

function parseRetryAfterSeconds(headerValue: string | null): number | null {
  if (!headerValue) return null;
  const trimmed = headerValue.trim();
  if (!/^\d+$/.test(trimmed)) return null;
  const parsed = Number.parseInt(trimmed, 10);
  return Number.isFinite(parsed) && parsed > 0 ? parsed : null;
}

export interface IngestRecipeResult {
  recipe: Recipe;
  duplicate: boolean;
}

async function requestJsonWithResponse<T>(
  path: string,
  init: RequestInit = {},
  timeoutMs = 8000,
  options: { includeAuth?: boolean } = {},
): Promise<{ data: T; response: Response }> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);

  try {
    const response = await fetch(`${getApiBase()}${path}`, {
      ...init,
      headers: {
        ...buildHeaders(Boolean(init.body), options),
        ...(init.headers ?? {}),
      },
      signal: controller.signal,
    });

    if (!response.ok) {
      let detail = `HTTP ${response.status}`;
      try {
        const text = await response.text();
        if (text) detail = text.slice(0, 200);
      } catch {
        // ignore body read errors
      }
      const retryAfterSeconds = parseRetryAfterSeconds(response.headers.get('retry-after'));
      throw new ApiError(detail, response.status, retryAfterSeconds);
    }

    if (response.status === 204) {
      return { data: undefined as T, response };
    }

    const contentType = response.headers.get('content-type') ?? '';
    if (!contentType.includes('application/json')) {
      throw new ApiError('Unexpected non-JSON response from API', response.status);
    }

    return { data: (await response.json()) as T, response };
  } finally {
    clearTimeout(timer);
  }
}

async function requestJson<T>(
  path: string,
  init: RequestInit = {},
  timeoutMs = 8000,
  options: { includeAuth?: boolean } = {},
): Promise<T> {
  const { data } = await requestJsonWithResponse<T>(path, init, timeoutMs, options);
  return data;
}

export async function fetchAuthStatus(): Promise<AuthStatusResponse> {
  const data = await requestJson<Partial<AuthStatusResponse>>(
    '/api/auth/status',
    { method: 'GET' },
    5000,
  );
  if (
    typeof data?.auth_required !== 'boolean' ||
    typeof data?.authenticated !== 'boolean'
  ) {
    throw new ApiError('Unexpected auth status payload from API', 500);
  }
  return {
    auth_required: data.auth_required,
    authenticated: data.authenticated,
  };
}

export async function loginWithPasscode(passcode: string): Promise<LoginResponse> {
  const data = await requestJson<Partial<LoginResponse>>(
    '/api/auth/login',
    {
      method: 'POST',
      body: JSON.stringify({ passcode }),
    },
    10000,
    { includeAuth: false },
  );
  if (typeof data?.auth_required !== 'boolean') {
    throw new ApiError('Unexpected login payload from API', 500);
  }
  const token = typeof data.token === 'string' ? data.token.trim() : null;
  if (data.auth_required && !token) {
    throw new ApiError('Missing session token in login response', 500);
  }
  return {
    auth_required: data.auth_required,
    token,
    expires_at: typeof data.expires_at === 'string' ? data.expires_at : null,
  };
}

export async function fetchRecipes(
  updatedSince?: string | null,
): Promise<RecipeListResponse> {
  const query = updatedSince
    ? `?updated_since=${encodeURIComponent(updatedSince)}`
    : '';
  return requestJson<RecipeListResponse>(`/api/recipes${query}`, { method: 'GET' }, 5000);
}

export async function fetchRecipe(id: string): Promise<Recipe> {
  return requestJson<Recipe>(
    `/api/recipes/${encodeURIComponent(id)}`,
    { method: 'GET' },
    6000,
  );
}

export async function ingestRecipe(payload: IngestRecipeRequest): Promise<IngestRecipeResult> {
  const { data, response } = await requestJsonWithResponse<Recipe>(
    '/api/recipes/ingest',
    {
      method: 'POST',
      body: JSON.stringify(payload),
    },
    20000,
  );
  const normalizedHeader = response.headers.get('x-recipe-duplicate')?.trim().toLowerCase();
  const duplicate = normalizedHeader
    ? normalizedHeader === 'true'
    : response.status === 200;
  return { recipe: data, duplicate };
}

export async function updateRecipe(
  id: string,
  patch: UpdateRecipeRequest,
): Promise<Recipe> {
  return requestJson<Recipe>(
    `/api/recipes/${encodeURIComponent(id)}`,
    {
      method: 'PATCH',
      body: JSON.stringify(patch),
    },
    8000,
  );
}

export async function deleteRecipe(id: string): Promise<void> {
  await requestJson<void>(
    `/api/recipes/${encodeURIComponent(id)}`,
    { method: 'DELETE' },
    8000,
  );
}
