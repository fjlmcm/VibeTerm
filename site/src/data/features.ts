// 核心特性结构 —— 文案走 i18n(features.* key),此处只定义分组/顺序。
// 与产品 about.*/features.* 对齐(src 来源:web/packages/ui-core/src/i18n)。

export type FeatureGroup = 'agent' | 'terminal' | 'productivity';

export interface Feature {
  /** i18n key 后缀:features.<id>.label / desc */
  id: string;
  group: FeatureGroup;
}

export const FEATURE_GROUPS: FeatureGroup[] = ['agent', 'terminal', 'productivity'];

export const FEATURES: Feature[] = [
  { id: 'sniff', group: 'agent' },
  { id: 'monitor', group: 'agent' },
  { id: 'split', group: 'terminal' },
  { id: 'floating', group: 'terminal' },
  { id: 'render', group: 'terminal' },
  { id: 'palette', group: 'productivity' },
  { id: 'prompts', group: 'productivity' },
  { id: 'statusbar', group: 'productivity' },
  { id: 'notify', group: 'productivity' },
  { id: 'theme', group: 'productivity' },
];

export function featuresByGroup(group: FeatureGroup): Feature[] {
  return FEATURES.filter((f) => f.group === group);
}
