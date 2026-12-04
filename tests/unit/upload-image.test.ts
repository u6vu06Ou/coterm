import { describe, expect, it, vi } from "vitest";
import { fitJpegToBudget, UPLOAD_BASE64_BUDGET } from "../../src/renderer/src/components/upload-image";
import { MAX_BODY_BYTES } from "../../src/main/web/web-server";

describe("phone image upload budget", () => {
  it("fits inside one web RPC body with room for the JSON envelope", () => {
    expect(UPLOAD_BASE64_BUDGET + 2_000).toBeLessThan(MAX_BODY_BYTES);
  });

  it("returns the first encoding that fits", async () => {
    const encode = vi.fn((maxDim: number) => "A".repeat(maxDim >= 1568 ? 50 : 10));
    await expect(fitJpegToBudget(encode, 100)).resolves.toHaveLength(50);
    expect(encode).toHaveBeenCalledTimes(1);
  });

  it("steps size and quality down until a detailed photo fits", async () => {
    const encode = vi.fn((maxDim: number, quality: number) => "A".repeat(Math.round(maxDim * quality * 1_000)));
    const result = await fitJpegToBudget(encode, UPLOAD_BASE64_BUDGET);
    expect(result.length).toBeLessThanOrEqual(UPLOAD_BASE64_BUDGET);
    expect(encode.mock.calls.length).toBeGreaterThan(1);
    const dims = encode.mock.calls.map(([maxDim]) => maxDim);
    expect([...dims].sort((a, b) => b - a)).toEqual(dims);
  });

  it("fails clearly instead of sending a body the server rejects", async () => {
    await expect(fitJpegToBudget(() => "A".repeat(10), 5)).rejects.toThrow("圖片太大");
  });
});
