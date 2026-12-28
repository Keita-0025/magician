export const DEFAULT_MAX_DIMENSION = 960;
export const DEFAULT_MAX_BYTES = 200 * 1024;
export const MAX_COVER_IMAGE_CHARS = 300_000;

const MAX_RAW_FILE_BYTES = 20 * 1024 * 1024;
const DEFAULT_QUALITIES = [0.8, 0.72, 0.62, 0.5, 0.4] as const;
const DEFAULT_FALLBACK_DIMENSIONS = [720, 560, 420] as const;

const SAFE_DATA_IMAGE_RE =
  /^data:image\/(jpeg|png|webp);base64,(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=|[A-Za-z0-9+/]{4})$/i;
const CONTROL_CHAR_RE = /[\u0000-\u001F\u007F-\u009F]/;

export type CoverImageMimeType = 'image/webp' | 'image/jpeg';

export interface DecodedImageSource {
  width: number;
  height: number;
  source: unknown;
  close?: () => void;
}

export interface ImageCompressAdapter {
  decode(file: Blob): Promise<DecodedImageSource>;
  encode(
    source: unknown,
    width: number,
    height: number,
    mimeType: CoverImageMimeType,
    quality: number,
  ): Promise<string>;
}

export interface CompressCoverImageOptions {
  maxDimension?: number;
  maxBytes?: number;
  maxChars?: number;
  qualities?: readonly number[];
  fallbackDimensions?: readonly number[];
  adapter?: ImageCompressAdapter;
}

export interface CompressedCoverImage {
  dataUrl: string;
  mimeType: CoverImageMimeType;
  width: number;
  height: number;
  bytes: number;
}

export function isSafeCoverImageUrl(value: string | null | undefined): boolean {
  if (typeof value !== 'string') return false;
  const trimmed = value.trim();
  if (!trimmed || trimmed.length > MAX_COVER_IMAGE_CHARS || CONTROL_CHAR_RE.test(trimmed)) {
    return false;
  }

  if (SAFE_DATA_IMAGE_RE.test(trimmed)) {
    return true;
  }

  if (trimmed.toLowerCase().startsWith('https://') && !/^https:\/\/[/\\]/i.test(trimmed)) {
    try {
      const parsed = new URL(trimmed);
      return (
        parsed.protocol === 'https:' &&
        parsed.hostname.length > 0 &&
        parsed.username === '' &&
        parsed.password === '' &&
        parsed.toString().length <= MAX_COVER_IMAGE_CHARS
      );
    } catch {
      return false;
    }
  }

  return false;
}

export function computeResizedDimensions(
  width: number,
  height: number,
  maxDimension = DEFAULT_MAX_DIMENSION,
): { width: number; height: number } {
  if (!Number.isFinite(width) || !Number.isFinite(height) || width <= 0 || height <= 0) {
    return { width: 1, height: 1 };
  }

  const safeMax =
    Number.isFinite(maxDimension) && maxDimension >= 1 ? Math.floor(maxDimension) : 1;
  const srcWidth = Math.max(1, Math.round(width));
  const srcHeight = Math.max(1, Math.round(height));
  const longest = Math.max(srcWidth, srcHeight);

  if (longest <= safeMax) {
    return { width: srcWidth, height: srcHeight };
  }

  const scale = safeMax / longest;
  return {
    width: Math.max(1, Math.round(srcWidth * scale)),
    height: Math.max(1, Math.round(srcHeight * scale)),
  };
}

export function estimateDataUrlBytes(dataUrl: string): number {
  const commaIndex = dataUrl.indexOf(',');
  if (commaIndex === -1) return 0;

  const base64 = dataUrl.slice(commaIndex + 1).trim();
  if (!base64) return 0;

  const padding = base64.endsWith('==') ? 2 : base64.endsWith('=') ? 1 : 0;
  return Math.max(0, Math.floor((base64.length * 3) / 4) - padding);
}

function decodeViaHtmlImage(file: Blob): Promise<DecodedImageSource> {
  if (
    typeof Image === 'undefined' ||
    typeof URL === 'undefined' ||
    typeof URL.createObjectURL !== 'function'
  ) {
    return Promise.reject(new Error('この環境では画像を読み込めません'));
  }

  const objectUrl = URL.createObjectURL(file);
  return new Promise<DecodedImageSource>((resolve, reject) => {
    const img = new Image();
    img.decoding = 'async';

    img.onload = () => {
      URL.revokeObjectURL(objectUrl);
      resolve({
        width: img.naturalWidth || img.width,
        height: img.naturalHeight || img.height,
        source: img,
      });
    };

    img.onerror = () => {
      URL.revokeObjectURL(objectUrl);
      reject(new Error('画像の読み込みに失敗しました'));
    };

    img.src = objectUrl;
  });
}

function createBrowserAdapter(): ImageCompressAdapter {
  return {
    async decode(file: Blob): Promise<DecodedImageSource> {
      if (typeof globalThis.createImageBitmap === 'function') {
        try {
          const bitmap = await globalThis.createImageBitmap(file);
          return {
            width: bitmap.width,
            height: bitmap.height,
            source: bitmap,
            close: () => {
              if (typeof bitmap.close === 'function') {
                bitmap.close();
              }
            },
          };
        } catch {
          // Fall back to HTMLImageElement when createImageBitmap fails.
        }
      }
      return decodeViaHtmlImage(file);
    },

    async encode(
      source: unknown,
      width: number,
      height: number,
      mimeType: CoverImageMimeType,
      quality: number,
    ): Promise<string> {
      if (typeof document === 'undefined') {
        throw new Error('この環境では画像を圧縮できません');
      }

      const canvas = document.createElement('canvas');
      canvas.width = width;
      canvas.height = height;

      try {
        const ctx = canvas.getContext('2d');
        if (!ctx) {
          throw new Error('画像の描画コンテキストを取得できませんでした');
        }

        if (mimeType === 'image/jpeg') {
          ctx.fillStyle = '#ffffff';
          ctx.fillRect(0, 0, width, height);
        }

        ctx.drawImage(source as CanvasImageSource, 0, 0, width, height);
        return canvas.toDataURL(mimeType, quality);
      } finally {
        canvas.width = 0;
        canvas.height = 0;
      }
    },
  };
}

function buildDimensionLadder(
  maxDimension: number,
  fallbackDimensions: readonly number[],
): number[] {
  const result: number[] = [];
  const candidates = [maxDimension, ...fallbackDimensions.filter((dim) => dim < maxDimension)];
  for (const dim of candidates) {
    const rounded = Math.max(1, Math.floor(dim));
    if (!result.includes(rounded)) {
      result.push(rounded);
    }
  }
  return result;
}

export async function compressCoverImage(
  file: Blob,
  options: CompressCoverImageOptions = {},
): Promise<CompressedCoverImage> {
  const baseMime = (file.type || '').split(';')[0].trim().toLowerCase();
  if (baseMime === 'image/svg+xml') {
    throw new Error('SVG形式の画像はカバー写真に使用できません（JPEG・PNG・WebPを選択してください）');
  }
  if (!baseMime.startsWith('image/')) {
    throw new Error('画像ファイルを選択してください（JPEG・PNG・WebP形式に対応しています）');
  }
  if (file.size > MAX_RAW_FILE_BYTES) {
    throw new Error('画像サイズが大きすぎます（20MB以下の画像を選択してください）');
  }

  const maxDimension = options.maxDimension ?? DEFAULT_MAX_DIMENSION;
  const maxBytes = options.maxBytes ?? DEFAULT_MAX_BYTES;
  const maxChars = options.maxChars ?? MAX_COVER_IMAGE_CHARS;
  const qualities =
    options.qualities && options.qualities.length > 0 ? options.qualities : DEFAULT_QUALITIES;
  const fallbackDimensions = options.fallbackDimensions ?? DEFAULT_FALLBACK_DIMENSIONS;
  const adapter = options.adapter ?? createBrowserAdapter();

  const decoded = await adapter.decode(file);
  try {
    if (
      !Number.isFinite(decoded.width) ||
      !Number.isFinite(decoded.height) ||
      decoded.width <= 0 ||
      decoded.height <= 0
    ) {
      throw new Error('画像のサイズを取得できませんでした');
    }

    const dimensionLadder = buildDimensionLadder(maxDimension, fallbackDimensions);
    const triedDimensions = new Set<string>();
    let webpSupported = true;

    for (const dim of dimensionLadder) {
      const { width, height } = computeResizedDimensions(decoded.width, decoded.height, dim);
      const dimKey = `${width}x${height}`;
      if (triedDimensions.has(dimKey)) {
        continue;
      }
      triedDimensions.add(dimKey);

      for (const quality of qualities) {
        let mimeType: CoverImageMimeType = webpSupported ? 'image/webp' : 'image/jpeg';
        let dataUrl = await adapter.encode(decoded.source, width, height, mimeType, quality);

        if (mimeType === 'image/webp' && !dataUrl.startsWith('data:image/webp;base64,')) {
          webpSupported = false;
          mimeType = 'image/jpeg';
          dataUrl = await adapter.encode(decoded.source, width, height, mimeType, quality);
        }

        if (!dataUrl.startsWith(`data:${mimeType};base64,`)) {
          continue;
        }

        const bytes = estimateDataUrlBytes(dataUrl);
        if (bytes > 0 && bytes <= maxBytes && dataUrl.length <= maxChars && isSafeCoverImageUrl(dataUrl)) {
          return {
            dataUrl,
            mimeType,
            width,
            height,
            bytes,
          };
        }
      }
    }

    throw new Error(
      '画像を200KB以下に圧縮できませんでした。より小さい画像や別の形式をお試しください',
    );
  } finally {
    decoded.close?.();
  }
}
