export interface SvgOptions {
  layout?: 'stacked' | 'cutouts' | 'grouped-cutouts';
  thinStroke?: boolean;
}

export interface Tracer {
  convert(imageBytes: Uint8Array | ArrayBuffer, options?: SvgOptions): string;
}

export default function createTracer(): Promise<Tracer>;
