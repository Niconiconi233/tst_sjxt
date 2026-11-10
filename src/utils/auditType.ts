/**
 * 审计类型的「审计对象」判定：对人 / 对事。
 *
 * 业务上审计类型分两大类：
 * - 对人（如经济责任审计、离任审计）：审的是领导干部个人，需要登记「被审计对象」；
 * - 对事（如预算执行审计、专项资金审计）：审的是单位或事项，不需要被审计对象。
 *
 * 判定顺序：
 * 1. 字典 `audit_type` 条目的**备注**里写「对人」/「对事」时以备注为准
 *    （系统设置 → 字典配置，业务人员可自行调整，不必改代码）；
 * 2. 未配置备注时按类型名称关键词兜底（经济责任、离任、任中、履职……）。
 */
export type AuditTargetKind = 'person' | 'matter';

/** 名称里出现这些词的审计类型，默认视为「对人」 */
const PERSON_KEYWORDS = ['经济责任', '离任', '任中', '履职', '领导干部'];

export function auditTargetKind(type: string, remark?: string): AuditTargetKind {
  const r = (remark ?? '').trim();
  if (r) {
    if (/对人|对个人|人员|领导干部/.test(r)) return 'person';
    if (/对事|对单位|单位|事项/.test(r)) return 'matter';
  }
  const t = (type ?? '').trim();
  return PERSON_KEYWORDS.some((k) => t.includes(k)) ? 'person' : 'matter';
}

/** 是否需要对被审计对象（对人审计） */
export function needsAuditedTarget(type: string, remark?: string): boolean {
  return auditTargetKind(type, remark) === 'person';
}
