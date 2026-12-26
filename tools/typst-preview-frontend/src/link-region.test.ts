import { describe, expect, it } from "vitest";
import { contentBounds, pageRegion } from "./link-region";

describe("paged link region", () => {
  const page = { width: 600, height: 840 };

  it("shows the text column with context above and below the target", () => {
    const target = { page: 2, x: 72, y: 500 };
    const region = pageRegion(page, target)!;
    expect(region.lo.y).toBeLessThan(target.y);
    expect(region.hi.x).toBeGreaterThan(528);
    expect(region.hi.y).toBeGreaterThan(target.y);
  });

  it.each([
    [0, 0],
    [600, 840],
    [72, 830],
    [570, 10],
  ])("keeps (%i, %i) inside the page window", (x, y) => {
    const region = pageRegion(page, { page: 1, x, y })!;
    expect(region.lo.x).toBeGreaterThanOrEqual(0);
    expect(region.lo.y).toBeGreaterThanOrEqual(0);
    expect(region.lo.x).toBeLessThanOrEqual(x);
    expect(region.lo.y).toBeLessThanOrEqual(y);
    expect(region.hi.x).toBeGreaterThanOrEqual(x);
    expect(region.hi.y).toBeGreaterThanOrEqual(y);
    expect(region.hi.x).toBeLessThanOrEqual(page.width);
    expect(region.hi.y).toBeLessThanOrEqual(page.height);
  });

  it("shows a small page in full and rejects invalid positions", () => {
    const target = { page: 1, x: 50, y: 70 };
    const small = { width: 120, height: 100 };
    expect(pageRegion(small, target)).toMatchObject({
      lo: { x: 0, y: 0 },
      hi: { x: 120, y: 100 },
    });
    expect(pageRegion(small, { ...target, x: NaN })).toBeUndefined();
    expect(pageRegion(small, { ...target, y: 101 })).toBeUndefined();
  });
});

describe("content-sized crops", () => {
  function pageWithInk(...blocks: [number, number, number, number][]) {
    const width = 240;
    const height = 320;
    const data = new Uint8ClampedArray(width * height * 4).fill(255);
    for (const [left, top, right, bottom] of blocks) {
      for (let y = top; y < bottom; y++) {
        for (let x = left; x < right; x++) {
          data[(y * width + x) * 4] = 0;
        }
      }
    }
    return { data, width, height } as ImageData;
  }

  it("fits a short note and gives a tall figure room for its caption", () => {
    const pixels = pageWithInk(
      [20, 20, 65, 30],
      [20, 54, 220, 236],
      [55, 244, 185, 254],
      [20, 268, 220, 280],
    );
    const note = contentBounds(pixels, 20, 1)!;
    const figure = contentBounds(pixels, 54, 1)!;
    expect(note.right - note.left).toBeLessThan(80);
    expect(note.bottom - note.top).toBeLessThan(40);
    expect(figure.top).toBeGreaterThanOrEqual(30);
    expect(figure.top).toBeLessThan(54);
    expect(figure.bottom).toBeGreaterThan(254);
    expect(figure.bottom).toBeLessThanOrEqual(268);
    expect(figure.right - figure.left).toBeGreaterThan(200);
  });

  it("includes wrapped lines at high pixel density and ignores distant blocks", () => {
    const pixels = pageWithInk([20, 40, 200, 58], [20, 70, 100, 88]);
    expect(contentBounds(pixels, 40, 2)?.bottom).toBeGreaterThan(88);
    expect(contentBounds(pixels, 180, 2)).toBeUndefined();
    expect(contentBounds(pageWithInk(), 0, 1)).toBeUndefined();
  });

  it("trims the background on a dark page", () => {
    const image = pageWithInk([30, 24, 170, 40]);
    for (let i = 0; i < image.data.length; i += 4) {
      image.data[i] = 255 - image.data[i];
      image.data[i + 1] = image.data[i + 2] = 20;
    }
    expect(contentBounds(image, 24, 1)).toEqual({ left: 18, top: 12, right: 182, bottom: 52 });
  });
});
