export interface MetricItem {
  name: string;
  value: number;
  unit: string;
}

export enum StatusBadge {
  Ready = "ZERO-CONFIG TS ACTIVE",
  Error = "ERROR",
}

export function formatMetric<T extends MetricItem>(item: T): string {
  return `${item.name}: ${item.value} ${item.unit}`;
}
