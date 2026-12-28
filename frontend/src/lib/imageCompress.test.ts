import { describe, expect, it, vi } from 'vitest';
import {
  DEFAULT_MAX_BYTES,
  DEFAULT_MAX_DIMENSION,
  MAX_COVER_IMAGE_CHARS,
  compressCoverImage,
  computeResizedDimensions,
  estimateDataUrlBytes,
  isSafeCoverImageUrl,
  type ImageCompressAdapter,
} from './imageCompress';

function makeDataUrl(mime: string, decodedByteCount: number): string {
  const base64Len = Math.ceil(decodedByteCount / 3) * 4;
  return `data:${mime};base64,${'A'.repeat(base64Len)}`;
}

describe('computeResizedDimensions', () => {
  it('preserves aspect ratio when downscaling landscape and portrait images', () => {
    expect(computeResizedDimensions(1920, 1080, DEFAULT_MAX_DIMENSION)).toEqual({
      width: 960,
      height: 540,
    });
    expect(computeResizedDimensions(1200, 2400, 960)).toEqual({
      width: 480,
      height: 960,
    });
  });

  it('never upscales images smaller than maxDimension', () => {
    expect(computeResizedDimensions(640, 480, 960)).toEqual({
      width: 640,
      height: 480,
    });
    expect(computeResizedDimensions(960, 720, 960)).toEqual({
      width: 960,
      height: 720,
    });
  });

  it('clamps minimum output dimensions to 1x1', () => {
    expect(computeResizedDimensions(10000, 1, 960)).toEqual({
      width: 960,
      height: 1,
    });
    expect(computeResizedDimensions(0, 0, 960)).toEqual({ width: 1, height: 1 });
    expect(computeResizedDimensions(-10, 50, 960)).toEqual({ width: 1, height: 1 });
    expect(computeResizedDimensions(Number.NaN, 100, 960)).toEqual({ width: 1, height: 1 });
  });
});

describe('estimateDataUrlBytes', () => {
  it('estimates decoded byte counts accurately including base64 padding', () => {
    expect(estimateDataUrlBytes('data:image/webp;base64,AA==')).toBe(1);
    expect(estimateDataUrlBytes('data:image/webp;base64,AAA=')).toBe(2);
    expect(estimateDataUrlBytes('data:image/webp;base64,AAAA')).toBe(3);
    expect(estimateDataUrlBytes(makeDataUrl('image/jpeg', 150_000))).toBe(150_000);
    expect(estimateDataUrlBytes('data:image/webp;base64,')).toBe(0);
    expect(estimateDataUrlBytes('not-a-data-url')).toBe(0);
  });
});

describe('isSafeCoverImageUrl', () => {
  it('allows https URLs and jpeg/png/webp base64 data URLs', () => {
    expect(isSafeCoverImageUrl('https://cdn.example.com/recipes/cover.webp')).toBe(true);
    expect(isSafeCoverImageUrl('  https://example.com/a/b.jpg?w=800  ')).toBe(true);
    expect(isSafeCoverImageUrl('data:image/jpeg;base64,/9j/4AAQSkZJRg==')).toBe(true);
    expect(isSafeCoverImageUrl('data:image/png;base64,iVBORw0KGgo=')).toBe(true);
    expect(isSafeCoverImageUrl('data:image/webp;base64,UklGRh4AAABXRUJQ')).toBe(true);
  });

  it('rejects svg+xml, javascript:, http:, credentials, control chars, malformed base64, and oversized values', () => {
    expect(isSafeCoverImageUrl('data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=')).toBe(false);
    expect(isSafeCoverImageUrl('javascript:alert(1)')).toBe(false);
    expect(isSafeCoverImageUrl('http://example.com/insecure.jpg')).toBe(false);
    expect(isSafeCoverImageUrl('data:image/webp;base64,')).toBe(false);
    expect(isSafeCoverImageUrl('data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7')).toBe(false);
    expect(isSafeCoverImageUrl('data:text/html;base64,PGh0bWw+PC9odG1sPg==')).toBe(false);
    expect(isSafeCoverImageUrl('https://')).toBe(false);
    expect(isSafeCoverImageUrl('https:///no-host.jpg')).toBe(false);
    expect(isSafeCoverImageUrl('https://\\no-host.jpg')).toBe(false);
    expect(isSafeCoverImageUrl('https://user:pass@example.com/a.jpg')).toBe(false);
    expect(isSafeCoverImageUrl('https://user@example.com/a.jpg')).toBe(false);
    expect(isSafeCoverImageUrl('https://:pass@example.com/a.jpg')).toBe(false);
    expect(isSafeCoverImageUrl('https://example.com/a\n.jpg')).toBe(false);
    expect(isSafeCoverImageUrl('https://example.com/a\u0000.jpg')).toBe(false);
    expect(isSafeCoverImageUrl('data:image/jpeg;base64,A')).toBe(false);
    expect(isSafeCoverImageUrl('data:image/jpeg;base64,A==')).toBe(false);
    expect(isSafeCoverImageUrl('data:image/jpeg;base64,====')).toBe(false);
    expect(isSafeCoverImageUrl('data:image/jpeg;base64,AAA')).toBe(false);
    expect(isSafeCoverImageUrl('')).toBe(false);
    expect(isSafeCoverImageUrl('   ')).toBe(false);
    expect(isSafeCoverImageUrl(null)).toBe(false);
    expect(isSafeCoverImageUrl(undefined)).toBe(false);

    const httpsBase = 'https://cdn.example.com/';
    const exactMaxHttps = `${httpsBase}${'a'.repeat(MAX_COVER_IMAGE_CHARS - httpsBase.length)}`;
    expect(exactMaxHttps.length).toBe(MAX_COVER_IMAGE_CHARS);
    expect(isSafeCoverImageUrl(exactMaxHttps)).toBe(true);
    expect(isSafeCoverImageUrl(`${exactMaxHttps}a`)).toBe(false);

    const dataBase = 'data:image/jpeg;base64,';
    const overMaxPayloadLen = Math.ceil((MAX_COVER_IMAGE_CHARS + 1 - dataBase.length) / 4) * 4;
    expect(isSafeCoverImageUrl(`${dataBase}${'A'.repeat(overMaxPayloadLen)}`)).toBe(false);
  });
});

describe('compressCoverImage', () => {
  it('reduces quality in stages until output fits under 200KB and closes decoded source', async () => {
    const closeSpy = vi.fn();
    const encodeCalls: Array<{ width: number; height: number; mimeType: string; quality: number }> =
      [];

    const adapter: ImageCompressAdapter = {
      async decode() {
        return { width: 1920, height: 1080, source: { kind: 'fake' }, close: closeSpy };
      },
      async encode(_source, width, height, mimeType, quality) {
        encodeCalls.push({ width, height, mimeType, quality });
        // Simulate quality 0.8 and 0.72 exceeding 200KB, quality 0.62 fitting under 200KB
        const size = quality > 0.65 ? DEFAULT_MAX_BYTES + 20_000 : 140 * 1024;
        return makeDataUrl(mimeType, size);
      },
    };

    const blob = new Blob(['fake-jpg'], { type: 'image/jpeg' });
    const result = await compressCoverImage(blob, { adapter });

    expect(result.mimeType).toBe('image/webp');
    expect(result.width).toBe(960);
    expect(result.height).toBe(540);
    expect(result.bytes).toBeLessThan(DEFAULT_MAX_BYTES);
    expect(result.dataUrl.length).toBeLessThanOrEqual(MAX_COVER_IMAGE_CHARS);
    expect(encodeCalls.map((c) => c.quality)).toEqual([0.8, 0.72, 0.62]);
    expect(closeSpy).toHaveBeenCalledTimes(1);
  });

  it('falls back to image/jpeg when browser silently encodes webp as image/png', async () => {
    const encodeCalls: Array<{ mimeType: string; quality: number }> = [];

    const adapter: ImageCompressAdapter = {
      async decode() {
        return { width: 800, height: 600, source: {} };
      },
      async encode(_source, _width, _height, mimeType, quality) {
        encodeCalls.push({ mimeType, quality });
        if (mimeType === 'image/webp') {
          // Simulate browser without WebP encode support returning PNG data URL
          return makeDataUrl('image/png', 100 * 1024);
        }
        // First JPEG quality too large, second fits
        const size = quality >= 0.8 ? DEFAULT_MAX_BYTES + 5_000 : 120 * 1024;
        return makeDataUrl('image/jpeg', size);
      },
    };

    const blob = new Blob(['fake-png'], { type: 'image/png' });
    const result = await compressCoverImage(blob, { adapter });

    expect(result.mimeType).toBe('image/jpeg');
    expect(result.dataUrl.startsWith('data:image/jpeg;base64,')).toBe(true);
    expect(result.width).toBe(800);
    expect(result.height).toBe(600);
    // WebP tried once, failed -> JPEG used for 0.8 and directly for 0.72 without retrying WebP
    expect(encodeCalls).toEqual([
      { mimeType: 'image/webp', quality: 0.8 },
      { mimeType: 'image/jpeg', quality: 0.8 },
      { mimeType: 'image/jpeg', quality: 0.72 },
    ]);
  });

  it('steps down maxDimension when quality ladder alone cannot fit under limit', async () => {
    const triedWidths: number[] = [];

    const adapter: ImageCompressAdapter = {
      async decode() {
        return { width: 2400, height: 1600, source: {} };
      },
      async encode(_source, width, _height, mimeType, quality) {
        triedWidths.push(width);
        // Only fits once width <= 560 and quality <= 0.72
        if (width <= 560 && quality <= 0.72) {
          return makeDataUrl(mimeType, 110 * 1024);
        }
        return makeDataUrl(mimeType, DEFAULT_MAX_BYTES + 40_000);
      },
    };

    const blob = new Blob(['huge-photo'], { type: 'image/jpeg' });
    const result = await compressCoverImage(blob, { adapter });

    expect(result.width).toBe(560);
    expect(result.height).toBe(373);
    expect(result.bytes).toBeLessThan(DEFAULT_MAX_BYTES);
    expect(triedWidths).toContain(960);
    expect(triedWidths).toContain(720);
    expect(triedWidths).toContain(560);
  });

  it('steps down when decoded bytes fit maxBytes but dataUrl exceeds maxChars', async () => {
    const encodeCalls: number[] = [];
    const adapter: ImageCompressAdapter = {
      async decode() {
        return { width: 1200, height: 800, source: {} };
      },
      async encode(_source, width, _height, mimeType, quality) {
        encodeCalls.push(quality);
        // Both are well under maxBytes (10KB), but first quality exceeds custom maxChars (1000)
        const decodedBytes = width === 960 && quality >= 0.8 ? 900 : 300;
        return makeDataUrl(mimeType, decodedBytes);
      },
    };

    const blob = new Blob(['photo'], { type: 'image/jpeg' });
    const result = await compressCoverImage(blob, {
      adapter,
      maxBytes: 10 * 1024,
      maxChars: 1000,
    });

    expect(result.dataUrl.length).toBeLessThanOrEqual(1000);
    expect(result.bytes).toBe(300);
    expect(encodeCalls).toEqual([0.8, 0.72]);
  });

  it('rejects non-image files, SVG files (including parameterized MIME), files over 20MB, and uncompressible images', async () => {
    const textFile = new Blob(['hello'], { type: 'text/plain' });
    await expect(compressCoverImage(textFile)).rejects.toThrow(/画像ファイル/);

    const svgFile = new Blob(['<svg></svg>'], { type: 'image/svg+xml' });
    await expect(compressCoverImage(svgFile)).rejects.toThrow(/SVG/);

    const parameterizedSvgFile = new Blob(['<svg></svg>'], {
      type: 'image/svg+xml; charset=utf-8',
    });
    await expect(compressCoverImage(parameterizedSvgFile)).rejects.toThrow(/SVG/);

    const oversizedBlob = {
      type: 'image/jpeg',
      size: 20 * 1024 * 1024 + 1,
    } as Blob;
    await expect(compressCoverImage(oversizedBlob)).rejects.toThrow(/20MB/);

    const closeSpy = vi.fn();
    const uncompressibleAdapter: ImageCompressAdapter = {
      async decode() {
        return { width: 1200, height: 900, source: {}, close: closeSpy };
      },
      async encode(_source, _width, _height, mimeType) {
        return makeDataUrl(mimeType, DEFAULT_MAX_BYTES + 10_000);
      },
    };
    const imgFile = new Blob(['dense-noise'], { type: 'image/png' });
    await expect(
      compressCoverImage(imgFile, { adapter: uncompressibleAdapter }),
    ).rejects.toThrow(/200KB/);
    expect(closeSpy).toHaveBeenCalledTimes(1);
  });

  it('still calls decoded.close() when adapter.encode throws', async () => {
    const closeSpy = vi.fn();
    const throwingAdapter: ImageCompressAdapter = {
      async decode() {
        return { width: 800, height: 600, source: {}, close: closeSpy };
      },
      async encode() {
        throw new Error('canvas encode failure');
      },
    };

    const imgFile = new Blob(['fake'], { type: 'image/png' });
    await expect(compressCoverImage(imgFile, { adapter: throwingAdapter })).rejects.toThrow(
      'canvas encode failure',
    );
    expect(closeSpy).toHaveBeenCalledTimes(1);
  });
});
