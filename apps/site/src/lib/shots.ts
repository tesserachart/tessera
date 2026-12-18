import type { ImageMetadata } from 'astro';

export const PHONE_MAX = 699;

const NARROWEST_COLUMN = { phone: 360, desk: 760 } as const;

export interface Frame {
  width: number;
  height: number;
}

export const WINDOW: Frame = { width: 1440, height: 900 };

export function widthsUpTo(img: ImageMetadata, steps: readonly number[]): number[] {
  return steps.filter((w) => w < img.width).concat(img.width);
}

export function shrinksSomewhere(width: number, phoneWidth: number): boolean {
  return phoneWidth > NARROWEST_COLUMN.phone || width > NARROWEST_COLUMN.desk;
}

export interface Box {
  x: number;
  y: number;
  w: number;
  h: number;
}

export function boxStyle(box: Box, frame: Frame): string {
  const pct = (part: number, whole: number): string => `${((part / whole) * 100).toFixed(2)}%`;
  return [
    `left:${pct(box.x, frame.width)}`,
    `top:${pct(box.y, frame.height)}`,
    `width:${pct(box.w, frame.width)}`,
    `height:${pct(box.h, frame.height)}`,
  ].join(';');
}
