export const MAX_COVER_IMAGE_DIMENSION = 960;
export const DEFAULT_COVER_IMAGE_QUALITY = 0.8;
export const MAX_COVER_IMAGE_BYTES = 200 * 1024;
export const MAX_COVER_IMAGE_CHARS = 300_000;

export interface ImageDimensions {
  width: number;
  height: number;
}

export interface CompressedImageResult {
  dataUrl: string;
  base64: string;
  mimeType: 'image/jpeg' | 'image/webp';
  width: number;
  height: number;
  byteLength: number;
}

export interface CanvasSurface {
  width: number;
  height: number;
  getContext(type: '2d'): {
    fillStyle: string;
    fillRect(x: number, y: number, w: number, h: number): void;
    drawImage(source: unknown, dx: number, dy: number, dw: number, dh: number): void;
  } | null;
  toDataURL(type?: string, quality?: number): string;
}

export interface LoadedImageSource {
  source: unknown;
  width: number;
  height: number;
  cleanup?: () => void;
}

export interface CompressImageOptions {
  maxDimension?: number;
  quality?: number;
  maxBytes?: number;
  maxChars?: number;
  preferredMime?: 'image/jpeg' | 'image/webp';
  canvasFactory?: () => CanvasSurface;
  imageLoader?: (file: File) => Promise<LoadedImageSource>;
}

const DISALLOWED_MIME_TYPES = new Set(['image/svg+xml']);
const QUALITY_FALLBACK_STEPS = [0.7, 0.58, 0.45];
const MIN_SCALE_DIMENSION = 320;

export function calculateTargetDimensions(
  width: number,
  height: number,
  maxDimension = MAX_COVER_IMAGE_DIMENSION,
): ImageDimensions {
  if (!Number.isFinite(width) || !Number.isFinite(height) || width <= 0 || height <= 0) {
    throw new Error('画像のサイズを読み取れませんでした。');
  }
  const safeMax = Math.max(1, Math.floor(maxDimension));
  const longest = Math.max(width, height);
  if (longest <= safeMax) {
    return {
      width: Math.max(1, Math.round(width)),
      height: Math.max(1, Math.round(height)),
    };
  }
  const scale = safeMax / longest;
  return {
    width: Math.max(1, Math.round(width * scale)),
    height: Math.max(1, Math.round(height * scale)),
  };
}

export function estimateDataUrlBytes(dataUrl: string): number {
  const commaIdx = dataUrl.indexOf(',');
  if (commaIdx === -1) return 0;
  const base64 = dataUrl.slice(commaIdx + 1).replace(/\s+/g, '');
  if (base64.length === 0) return 0;
  const padding = base64.endsWith('==') ? 2 : base64.endsWith('=') ? 1 : 0;
  return Math.max(0, Math.floor((base64.length * 3) / 4) - padding);
}

const BASE64_PATTERN =
  /^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/;

function utf8ByteLength(value: string): number {
  return new TextEncoder().encode(value).length;
}

export function getSafeCoverImage(value: string | null | undefined): string | null {
  if (typeof value !== 'string') {
    return null;
  }
  if (/[\u0000-\u001f\u007f-\u009f]/.test(value)) {
    return null;
  }
  const trimmed = value.trim();
  if (!trimmed || utf8ByteLength(trimmed) > MAX_COVER_IMAGE_CHARS) {
    return null;
  }
  if (/\s/.test(trimmed)) {
    return null;
  }
  if (/^https:\/\//i.test(trimmed)) {
    try {
      const parsed = new URL(trimmed);
      if (
        parsed.protocol !== 'https:' ||
        parsed.hostname.length === 0 ||
        parsed.username.length > 0 ||
        parsed.password.length > 0
      ) {
        return null;
      }
      const normalized = parsed.toString();
      return utf8ByteLength(normalized) <= MAX_COVER_IMAGE_CHARS ? normalized : null;
    } catch {
      return null;
    }
  }
  const commaIdx = trimmed.indexOf(',');
  if (commaIdx === -1) return null;
  const prefix = trimmed.slice(0, commaIdx).toLowerCase();
  const payload = trimmed.slice(commaIdx + 1);
  if (
    prefix !== 'data:image/jpeg;base64' &&
    prefix !== 'data:image/png;base64' &&
    prefix !== 'data:image/webp;base64'
  ) {
    return null;
  }
  if (payload.length === 0 || payload.length % 4 !== 0 || !BASE64_PATTERN.test(payload)) {
    return null;
  }
  const normalized = `${prefix},${payload}`;
  return utf8ByteLength(normalized) <= MAX_COVER_IMAGE_CHARS ? normalized : null;
}

export function isValidCoverImageUrl(value: string): boolean {
  return getSafeCoverImage(value) !== null;
}

function defaultCanvasFactory(): CanvasSurface {
  if (typeof document === 'undefined') {
    throw new Error('画像の圧縮にはブラウザ環境が必要です。');
  }
  return document.createElement('canvas') as unknown as CanvasSurface;
}

function defaultImageLoader(file: File): Promise<LoadedImageSource> {
  if (typeof URL === 'undefined' || typeof Image === 'undefined') {
    return Promise.reject(new Error('画像の読み込みにはブラウザ環境が必要です。'));
  }
  return new Promise((resolve, reject) => {
    const objectUrl = URL.createObjectURL(file);
    const img = new Image();
    img.onload = () => {
      resolve({
        source: img,
        width: img.naturalWidth || img.width,
        height: img.naturalHeight || img.height,
        cleanup: () => URL.revokeObjectURL(objectUrl),
      });
    };
    img.onerror = () => {
      URL.revokeObjectURL(objectUrl);
      reject(new Error('画像の読み込みに失敗しました。'));
    };
    img.src = objectUrl;
  });
}

function encodeCanvas(
  canvas: CanvasSurface,
  preferredMime: 'image/jpeg' | 'image/webp',
  quality: number,
): { dataUrl: string; mimeType: 'image/jpeg' | 'image/webp' } {
  const first = canvas.toDataURL(preferredMime, quality);
  if (first.toLowerCase().startsWith(`data:${preferredMime};base64,`)) {
    return { dataUrl: first, mimeType: preferredMime };
  }
  const fallbackMime: 'image/jpeg' | 'image/webp' =
    preferredMime === 'image/webp' ? 'image/jpeg' : 'image/webp';
  const second = canvas.toDataURL(fallbackMime, quality);
  if (second.toLowerCase().startsWith(`data:${fallbackMime};base64,`)) {
    return { dataUrl: second, mimeType: fallbackMime };
  }
  throw new Error('画像の圧縮出力に対応していないブラウザです。');
}

function renderToCanvas(
  canvas: CanvasSurface,
  source: unknown,
  width: number,
  height: number,
): void {
  canvas.width = width;
  canvas.height = height;
  const ctx = canvas.getContext('2d');
  if (!ctx) {
    throw new Error('画像の描画コンテキストを初期化できませんでした。');
  }
  ctx.fillStyle = '#FFFFFF';
  ctx.fillRect(0, 0, width, height);
  ctx.drawImage(source, 0, 0, width, height);
}

export async function compressImageFile(
  file: File,
  options: CompressImageOptions = {},
): Promise<CompressedImageResult> {
  const mimeLower = (file.type || '').toLowerCase();
  if (!mimeLower.startsWith('image/') || DISALLOWED_MIME_TYPES.has(mimeLower)) {
    throw new Error('JPEG・PNG・WebP の画像ファイルを選択してください。');
  }

  const maxDimension = options.maxDimension ?? MAX_COVER_IMAGE_DIMENSION;
  const initialQuality = options.quality ?? DEFAULT_COVER_IMAGE_QUALITY;
  const maxBytes = options.maxBytes ?? MAX_COVER_IMAGE_BYTES;
  const maxChars = options.maxChars ?? MAX_COVER_IMAGE_CHARS;
  const preferredMime = options.preferredMime ?? 'image/jpeg';
  const canvasFactory = options.canvasFactory ?? defaultCanvasFactory;
  const imageLoader = options.imageLoader ?? defaultImageLoader;

  const loaded = await imageLoader(file);
  try {
    const canvas = canvasFactory();
    let current = calculateTargetDimensions(loaded.width, loaded.height, maxDimension);
    const qualities = [
      initialQuality,
      ...QUALITY_FALLBACK_STEPS.filter((q) => q < initialQuality),
    ];

    for (let scaleAttempt = 0; scaleAttempt < 4; scaleAttempt += 1) {
      renderToCanvas(canvas, loaded.source, current.width, current.height);

      for (const quality of qualities) {
        const encoded = encodeCanvas(canvas, preferredMime, quality);
        const byteLength = estimateDataUrlBytes(encoded.dataUrl);
        if (byteLength > 0 && byteLength < maxBytes && encoded.dataUrl.length <= maxChars) {
          const commaIdx = encoded.dataUrl.indexOf(',');
          return {
            dataUrl: encoded.dataUrl,
            base64: encoded.dataUrl.slice(commaIdx + 1),
            mimeType: encoded.mimeType,
            width: current.width,
            height: current.height,
            byteLength,
          };
        }
      }

      const nextLongest = Math.floor(Math.max(current.width, current.height) * 0.8);
      if (nextLongest < MIN_SCALE_DIMENSION) {
        break;
      }
      current = calculateTargetDimensions(loaded.width, loaded.height, nextLongest);
    }

    const maxKb = Math.max(1, Math.round(maxBytes / 1024));
    throw new Error(`画像を${maxKb}KB未満に圧縮できませんでした。別の画像をお試しください。`);
  } finally {
    loaded.cleanup?.();
  }
}
