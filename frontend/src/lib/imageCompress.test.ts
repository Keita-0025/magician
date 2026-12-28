import { describe, expect, it, vi } from 'vitest';
import {
  calculateTargetDimensions,
  compressImageFile,
  estimateDataUrlBytes,
  getSafeCoverImage,
  isValidCoverImageUrl,
  MAX_COVER_IMAGE_CHARS,
  type CanvasSurface,
} from './imageCompress';

function makeDataUrl(mime: string, byteLength: number): string {
  const b64Len = Math.ceil(byteLength / 3) * 4;
  return `data:${mime};base64,${'A'.repeat(b64Len)}`;
}

describe('imageCompress', () => {
  it('resizes longest side to at most 960px while preserving aspect ratio', () => {
    expect(calculateTargetDimensions(1920, 1080)).toEqual({ width: 960, height: 540 });
    expect(calculateTargetDimensions(1200, 2400)).toEqual({ width: 480, height: 960 });
    expect(calculateTargetDimensions(800, 600)).toEqual({ width: 800, height: 600 });
    expect(() => calculateTargetDimensions(0, 100)).toThrow();
  });

  it('estimates decoded byte length from base64 data URLs accurately', () => {
    expect(estimateDataUrlBytes('data:image/jpeg;base64,AAAA')).toBe(3);
    expect(estimateDataUrlBytes('data:image/jpeg;base64,AAA=')).toBe(2);
    expect(estimateDataUrlBytes('data:image/jpeg;base64,AA==')).toBe(1);
    expect(estimateDataUrlBytes('invalid')).toBe(0);
  });

  it('validates allowed cover_image URLs and rejects unsafe, malformed, or oversized inputs', () => {
    expect(getSafeCoverImage('HTTPS://CDN.EXAMPLE.COM/photo.jpg')).toBe(
      'https://cdn.example.com/photo.jpg',
    );
    expect(isValidCoverImageUrl('https://cdn.example.com/photo.jpg')).toBe(true);
    expect(isValidCoverImageUrl('data:image/jpeg;base64,AAAA')).toBe(true);
    expect(isValidCoverImageUrl('data:image/png;base64,AAAA')).toBe(true);
    expect(isValidCoverImageUrl('data:image/webp;base64,AAAA')).toBe(true);
    expect(getSafeCoverImage('DATA:IMAGE/PNG;BASE64,AAAA')).toBe('data:image/png;base64,AAAA');

    expect(isValidCoverImageUrl('http://example.com/photo.jpg')).toBe(false);
    expect(isValidCoverImageUrl('https://user:pass@example.com/photo.jpg')).toBe(false);
    expect(isValidCoverImageUrl('https://example.com/\u0085bad.jpg')).toBe(false);
    expect(isValidCoverImageUrl('javascript:alert(1)')).toBe(false);
    expect(isValidCoverImageUrl('data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=')).toBe(false);
    expect(isValidCoverImageUrl('data:image/jpeg;base64,A')).toBe(false);
    expect(isValidCoverImageUrl('data:image/jpeg;base64,A===')).toBe(false);
    expect(isValidCoverImageUrl('')).toBe(false);
    expect(
      isValidCoverImageUrl(`data:image/jpeg;base64,${'A'.repeat(MAX_COVER_IMAGE_CHARS)}`),
    ).toBe(false);
  });

  it('rejects non-image and SVG files before loading', async () => {
    const svgFile = new File(['<svg></svg>'], 'bad.svg', { type: 'image/svg+xml' });
    const txtFile = new File(['hello'], 'note.txt', { type: 'text/plain' });

    await expect(compressImageFile(svgFile)).rejects.toThrow(
      'JPEG・PNG・WebP の画像ファイルを選択してください。',
    );
    await expect(compressImageFile(txtFile)).rejects.toThrow(
      'JPEG・PNG・WebP の画像ファイルを選択してください。',
    );
  });

  it('compresses large images to <=960px and <200KB, stepping down quality if needed', async () => {
    const cleanup = vi.fn();
    const fillRect = vi.fn();
    const drawImage = vi.fn();
    const calls: Array<{ width: number; height: number; mime: string; quality: number }> = [];

    const mockCanvas: CanvasSurface = {
      width: 0,
      height: 0,
      getContext: () => ({
        fillStyle: '',
        fillRect,
        drawImage,
      }),
      toDataURL: (type = 'image/jpeg', quality = 0.8) => {
        calls.push({ width: mockCanvas.width, height: mockCanvas.height, mime: type, quality });
        // Simulate first quality attempt (0.8) exceeding 200KB, second attempt (0.7) succeeding under 200KB.
        if (quality >= 0.8) {
          return makeDataUrl(type, 240 * 1024);
        }
        return makeDataUrl(type, 90 * 1024);
      },
    };

    const file = new File([new Uint8Array([1, 2, 3])], 'dish.jpg', { type: 'image/jpeg' });
    const result = await compressImageFile(file, {
      canvasFactory: () => mockCanvas,
      imageLoader: async () => ({
        source: { mock: true },
        width: 2400,
        height: 1800,
        cleanup,
      }),
    });

    expect(result.width).toBe(960);
    expect(result.height).toBe(720);
    expect(result.mimeType).toBe('image/jpeg');
    expect(result.byteLength).toBeLessThan(200 * 1024);
    expect(result.dataUrl.startsWith('data:image/jpeg;base64,')).toBe(true);
    expect(calls.map((c) => c.quality)).toEqual([0.8, 0.7]);
    expect(fillRect).toHaveBeenCalledWith(0, 0, 960, 720);
    expect(drawImage).toHaveBeenCalledTimes(1);
    expect(cleanup).toHaveBeenCalledTimes(1);
  });

  it('falls back from unsupported WebP to JPEG and downscales dimensions when quality alone is insufficient', async () => {
    const mockCanvas: CanvasSurface = {
      width: 0,
      height: 0,
      getContext: () => ({
        fillStyle: '',
        fillRect: vi.fn(),
        drawImage: vi.fn(),
      }),
      toDataURL: (type = 'image/jpeg') => {
        // Simulate browser falling back to PNG when asked for webp.
        if (type === 'image/webp') {
          return makeDataUrl('image/png', 100 * 1024);
        }
        // Only fit under 200KB once width is scaled down below 800.
        if (mockCanvas.width >= 800) {
          return makeDataUrl('image/jpeg', 220 * 1024);
        }
        return makeDataUrl('image/jpeg', 120 * 1024);
      },
    };

    const file = new File([new Uint8Array([1, 2, 3])], 'detail.png', { type: 'image/png' });
    const result = await compressImageFile(file, {
      preferredMime: 'image/webp',
      canvasFactory: () => mockCanvas,
      imageLoader: async () => ({
        source: { mock: true },
        width: 1600,
        height: 1200,
      }),
    });

    expect(result.mimeType).toBe('image/jpeg');
    expect(result.width).toBeLessThan(800);
    expect(result.byteLength).toBeLessThan(200 * 1024);
  });

  it('invokes cleanup and throws a clear error reflecting maxBytes if image cannot fit', async () => {
    const cleanup = vi.fn();
    const mockCanvas: CanvasSurface = {
      width: 0,
      height: 0,
      getContext: () => ({
        fillStyle: '',
        fillRect: vi.fn(),
        drawImage: vi.fn(),
      }),
      toDataURL: (type = 'image/jpeg') => makeDataUrl(type, 260 * 1024),
    };

    const file = new File([new Uint8Array([1, 2, 3])], 'huge.png', { type: 'image/png' });
    await expect(
      compressImageFile(file, {
        maxBytes: 150 * 1024,
        canvasFactory: () => mockCanvas,
        imageLoader: async () => ({
          source: { mock: true },
          width: 1600,
          height: 1200,
          cleanup,
        }),
      }),
    ).rejects.toThrow('150KB未満に圧縮できませんでした');
    expect(cleanup).toHaveBeenCalledTimes(1);
  });
});
