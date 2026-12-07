// 用户可见文本的 grapheme 级工具(CJK 一等公民:按 code unit 截断会撕裂代理对 / ZWJ 序列)。

const GRAPHEME_SEGMENTER = new Intl.Segmenter(undefined, { granularity: "grapheme" });

export function graphemes(s: string): string[] {
  return Array.from(GRAPHEME_SEGMENTER.segment(s), (x) => x.segment);
}

/** 按 grapheme 截到最多 n 个;fromEnd 时保留尾部。不足 n 个原样返回。 */
export function truncateGraphemes(s: string, n: number, opts?: { fromEnd?: boolean }): string {
  const g = graphemes(s);
  if (g.length <= n) return s;
  return (opts?.fromEnd ? g.slice(g.length - n) : g.slice(0, n)).join("");
}
