import type {
  IngestRecipeRequest,
  Recipe,
  RecipeListResponse,
  UpdateRecipeRequest,
} from './types';

export class ApiError extends Error {
  readonly status: number;

  constructor(message: string, status: number) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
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

function getAuthToken(): string {
  return import.meta.env.VITE_API_AUTH_TOKEN?.trim() || '';
}

export function buildHeaders(hasJsonBody: boolean): Record<string, string> {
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
  const authToken = getAuthToken();
  if (authToken) {
    headers['Authorization'] = `Bearer ${authToken}`;
  }
  return headers;
}

async function requestJson<T>(
  path: string,
  init: RequestInit = {},
  timeoutMs = 8000,
): Promise<T> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);

  try {
    const response = await fetch(`${getApiBase()}${path}`, {
      ...init,
      headers: {
        ...buildHeaders(Boolean(init.body)),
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
      throw new ApiError(detail, response.status);
    }

    if (response.status === 204) {
      return undefined as T;
    }

    const contentType = response.headers.get('content-type') ?? '';
    if (!contentType.includes('application/json')) {
      throw new ApiError('Unexpected non-JSON response from API', response.status);
    }

    return (await response.json()) as T;
  } finally {
    clearTimeout(timer);
  }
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

export async function ingestRecipe(payload: IngestRecipeRequest): Promise<Recipe> {
  return requestJson<Recipe>(
    '/api/recipes/ingest',
    {
      method: 'POST',
      body: JSON.stringify(payload),
    },
    20000,
  );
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
