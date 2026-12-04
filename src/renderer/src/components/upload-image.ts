// Phone/browser image uploads travel as base64 inside one JSON RPC body, and
// the web server rejects bodies over 1 MB (MAX_BODY_BYTES). Re-encode as JPEG
// and step size/quality down until the payload fits, instead of letting a
// detailed camera photo fail with "Request too large.".

/** Base64 budget; leaves room for the JSON envelope and the file name. */
export const UPLOAD_BASE64_BUDGET = 900_000;

const ATTEMPTS: ReadonlyArray<{ maxDim: number; quality: number }> = [
  { maxDim: 1568, quality: 0.85 },
  { maxDim: 1568, quality: 0.72 },
  { maxDim: 1280, quality: 0.7 },
  { maxDim: 1024, quality: 0.65 },
  { maxDim: 800, quality: 0.6 },
  { maxDim: 640, quality: 0.5 },
];

/** Encoder returns base64 (no data: prefix) for the given bounds. */
export type JpegEncoder = (maxDim: number, quality: number) => Promise<string> | string;

export async function fitJpegToBudget(encode: JpegEncoder, budget = UPLOAD_BASE64_BUDGET): Promise<string> {
  for (const { maxDim, quality } of ATTEMPTS) {
    const encoded = await encode(maxDim, quality);
    if (encoded.length > 0 && encoded.length <= budget) return encoded;
  }
  throw new Error("圖片太大，縮小後仍超過上傳上限。");
}

/** Decode any browser-readable image (including iPhone HEIC on Safari) and
 *  return a JPEG small enough for one /api/rpc request. */
export async function prepareUploadImage(file: Blob): Promise<{ dataBase64: string; mimeType: "image/jpeg" }> {
  const bitmap = await createImageBitmap(file);
  try {
    const dataBase64 = await fitJpegToBudget((maxDim, quality) => {
      let { width, height } = bitmap;
      if (width > maxDim || height > maxDim) {
        const scale = maxDim / Math.max(width, height);
        width = Math.max(1, Math.round(width * scale));
        height = Math.max(1, Math.round(height * scale));
      }
      const canvas = document.createElement("canvas");
      canvas.width = width;
      canvas.height = height;
      const context = canvas.getContext("2d");
      if (!context) throw new Error("Canvas 2D context unavailable.");
      context.drawImage(bitmap, 0, 0, width, height);
      const dataUrl = canvas.toDataURL("image/jpeg", quality);
      return dataUrl.slice(dataUrl.indexOf(",") + 1);
    });
    return { dataBase64, mimeType: "image/jpeg" };
  } finally {
    bitmap.close?.();
  }
}
