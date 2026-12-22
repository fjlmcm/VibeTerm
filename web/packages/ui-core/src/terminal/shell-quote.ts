// 把文件路径以 shell 安全的方式拼成一行,塞回终端。
//
// POSIX(macOS / Linux)规则:
//   - 含 C0 / DEL 控制字节 → POSIX ANSI-C `$'...'` 编码(避免把原始 0x03/0x1b/\r/\n 注入 PTY)
//   - 无空格/特殊字符 → 原样
//   - 含空格或 shell 元字符 → 单引号包裹
//   - 路径自身含单引号 → 用 POSIX 标准的 `'\''` 转义
// Windows(pwsh / powershell / cmd)规则:
//   - Windows 文件名不允许控制字符 → 先剥离 C0 / DEL 控制字节
//   - 反斜杠是路径分隔符而非转义符,计入安全字符(排除 , = @ + 以防 PowerShell/cmd 参数解析歧义)
//   - 需要引号时用双引号 —— pwsh / powershell / cmd 三者都认;
//     转义 PowerShell 双引号内元字符(` → ``, $ → `$, " → `"),
//     并剥离非根目录尾部反斜杠 / 转义尾随反斜杠,防 `\"` 逃逸闭合引号。
//   - 多个路径用空格分隔

import { isWindowsPlatform } from "../keybindings";

const SAFE_CHARS_POSIX = /^[A-Za-z0-9_\-./:@%+,=]+$/;
const SAFE_CHARS_WIN = /^[A-Za-z0-9_\-.\\/:~]+$/;

function isControlCode(code: number): boolean {
  return code < 0x20 || code === 0x7f;
}

function hasControlChars(s: string): boolean {
  for (let i = 0; i < s.length; i++) {
    if (isControlCode(s.charCodeAt(i))) return true;
  }
  return false;
}

function stripControlChars(s: string): string {
  let out = "";
  for (let i = 0; i < s.length; i++) {
    if (!isControlCode(s.charCodeAt(i))) out += s[i];
  }
  return out;
}

function quotePosixAnsiC(s: string): string {
  let out = "$'";
  for (let i = 0; i < s.length; i++) {
    const code = s.charCodeAt(i);
    if (isControlCode(code)) {
      out += `\\x${code.toString(16).padStart(2, "0")}`;
    } else if (s[i] === "\\" || s[i] === "'") {
      out += `\\${s[i]}`;
    } else {
      out += s[i];
    }
  }
  return out + "'";
}

/** 单条路径的 shell 安全形式 */
export function shellQuoteOne(path: string): string {
  if (isWindowsPlatform()) {
    const clean = stripControlChars(path);
    if (SAFE_CHARS_WIN.test(clean)) return clean;
    // 非根目录去掉尾部反斜杠,避免 `\"` 转义闭合引号(Win32 CommandLineToArgvW / cmd)
    const trimmed = /^[A-Za-z]:\\+$/.test(clean)
      ? clean.slice(0, 3)
      : clean.replace(/\\+$/, "") || clean;
    let escaped = trimmed.replace(/[`$"]/g, "`$&");
    if (escaped.endsWith("\\")) escaped += "\\";
    return `"${escaped}"`;
  }
  if (hasControlChars(path)) return quotePosixAnsiC(path);
  if (SAFE_CHARS_POSIX.test(path)) return path;
  // POSIX 单引号转义:foo'bar → 'foo'\''bar'
  return "'" + path.replace(/'/g, "'\\''") + "'";
}

/** 多条路径拼成一行(空格分隔,各自按需引号) */
export function shellQuotePaths(paths: readonly string[]): string {
  return paths.map(shellQuoteOne).join(" ");
}
