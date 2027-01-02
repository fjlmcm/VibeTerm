// 致谢数据 —— 源:THIRD-PARTY-NOTICES.md + app about.inspiration.*
// 区块标题走 i18n;项目名/链接为事实,简述为英文中性描述。
// 无把握的链接宁可留空,只列名致谢,绝不写错 URL。

export interface CreditItem {
  name: string;
  url?: string;
  note?: string;
}

export interface CreditGroup {
  /** i18n key 后缀:credits.group.<id> */
  id: string;
  items: CreditItem[];
}

export const CREDIT_GROUPS: CreditGroup[] = [
  {
    id: 'framework',
    items: [
      { name: 'Tauri', url: 'https://tauri.app', note: 'Desktop runtime' },
      { name: 'SolidJS', url: 'https://solidjs.com', note: 'Reactive UI' },
      { name: 'xterm.js', url: 'https://xtermjs.org', note: 'Terminal frontend' },
    ],
  },
  {
    id: 'rust',
    items: [
      { name: 'portable-pty', url: 'https://github.com/wezterm/wezterm', note: 'PTY abstraction' },
      { name: 'tokio', url: 'https://tokio.rs' },
      { name: 'serde', url: 'https://serde.rs' },
      { name: 'specta', url: 'https://github.com/specta-rs/specta', note: 'Rust → TS IPC types' },
      { name: 'notify', url: 'https://github.com/notify-rs/notify' },
      { name: 'thiserror', url: 'https://github.com/dtolnay/thiserror' },
      { name: 'tracing', url: 'https://github.com/tokio-rs/tracing' },
    ],
  },
  {
    id: 'frontend',
    items: [
      { name: 'solid-dnd', url: 'https://github.com/thisbeyond/solid-dnd' },
      {
        name: 'Tauri plugins',
        note: 'clipboard / dialog / notification / updater / process / single-instance / opener',
      },
    ],
  },
  {
    id: 'inspiration',
    items: [
      { name: 'ccusage', url: 'https://github.com/ryoppippi/ccusage', note: '5h blocks & usage aggregation' },
      { name: 'Ghostty', url: 'https://github.com/ghostty-org/ghostty', note: 'Terminal ergonomics & OSC 133 UX' },
      { name: 'agentboard', url: 'https://github.com/backmeupplz/agentboard', note: 'Dependency unlocking & event streaming' },
      { name: 'WezTerm', url: 'https://github.com/wezterm/wezterm', note: 'PTY & terminal craft' },
      { name: 'Tabby', url: 'https://github.com/Eugeny/tabby', note: 'Terminal UX' },
      { name: 'Prowl', note: 'Agent status inspiration' },
      { name: 'CodexBar', note: 'Status bar inspiration' },
      { name: 'ccstatusline', note: 'Status line inspiration' },
    ],
  },
  {
    id: 'assets',
    items: [
      { name: 'Geist & Geist Mono', url: 'https://vercel.com/font', note: 'OFL-1.1 (site typography)' },
      { name: 'Color themes', note: 'Nord · Tokyo Night · Catppuccin · Solarized · Gruvbox · One Dark · GitHub' },
      { name: 'Pixabay', url: 'https://pixabay.com', note: 'Notification sounds' },
    ],
  },
];
