import type React from "react";
import { AlertTriangle, Check, X } from "lucide-react";
import { cn } from "../cn";
import { useUiTx } from "../tx";

export function Badge({
  variant = "neutral",
  className,
  ...props
}: React.HTMLAttributes<HTMLSpanElement> & {
  variant?: "neutral" | "xblue" | "outline" | "success" | "warning" | "danger";
}) {
  return (
    <span
      className={cn(
        "inline-flex items-center gap-1 rounded-full border px-2 py-0.5 text-[11px] font-sans font-medium whitespace-nowrap shrink-0",
        variant === "neutral" && "border-border bg-muted text-foreground/90",
        variant === "xblue" && "border-xblue/35 bg-xblue-soft text-xblue",
        variant === "outline" &&
          "border-control-border bg-muted/75 text-foreground/86",
        variant === "success" &&
          "border-[var(--status-ok-border)] bg-[var(--status-ok-bg)] text-[var(--status-ok-fg)]",
        variant === "warning" &&
          "border-[var(--status-warn-border)] bg-[var(--status-warn-bg)] text-[var(--status-warn-fg)]",
        variant === "danger" &&
          "border-[var(--status-err-border)] bg-[var(--status-err-bg)] text-[var(--status-err-fg)]",
        className,
      )}
      {...props}
    />
  );
}

export function StatText({
  label,
  value,
  className,
}: {
  label: React.ReactNode;
  value: React.ReactNode;
  className?: string;
}) {
  return (
    <span
      className={cn(
        "inline-flex items-center gap-1 text-xs text-muted-foreground whitespace-nowrap",
        className,
      )}
    >
      <span>{label}</span>
      <span className="font-mono-tech font-semibold text-foreground tabular-nums">
        {value}
      </span>
    </span>
  );
}

const STATUS_LABELS: Record<string, [string, string]> = {
  ACTIVE: ["启用", "Active"],
  ENABLED: ["已启用", "Enabled"],
  ONLINE: ["在线", "Online"],
  OK: ["正常", "OK"],
  READY: ["就绪", "Ready"],
  HEALTHY: ["健康", "Healthy"],
  SUCCEEDED: ["成功", "Succeeded"],
  SUCCESS: ["成功", "Success"],
  PUBLISHED: ["已发布", "Published"],
  VERIFIED: ["已校验", "Verified"],
  COMMITTED: ["已提交", "Committed"],
  DONE: ["已完成", "Done"],
  RESOLVED: ["已解决", "Resolved"],
  APPROVED: ["已通过", "Approved"],
  CONNECTED: ["已连接", "Connected"],
  NORMAL: ["正常", "Normal"],
  RUNNING: ["运行中", "Running"],
  IN_PROGRESS: ["进行中", "In Progress"],
  LIVE: ["活跃", "Live"],
  ACK: ["已确认", "Acked"],
  ACKED: ["已确认", "Acked"],
  PROCESSING: ["处理中", "Processing"],
  WARN: ["告警", "Warning"],
  WARNING: ["告警", "Warning"],
  PENDING: ["待处理", "Pending"],
  WAITING_APPROVAL: ["待审批", "Pending Approval"],
  DRAFT: ["草稿", "Draft"],
  DEGRADED: ["降级", "Degraded"],
  SUPPRESSED: ["已抑制", "Suppressed"],
  DENIED: ["拒绝", "Denied"],
  REFUND: ["退款", "Refund"],
  REFUNDED: ["已退款", "Refunded"],
  EXPIRING: ["即将过期", "Expiring"],
  FAILED: ["失败", "Failed"],
  FAIL: ["失败", "Failed"],
  ERROR: ["异常", "Error"],
  CRITICAL: ["严重", "Critical"],
  UNHEALTHY: ["异常", "Unhealthy"],
  OFFLINE: ["离线", "Offline"],
  BLOCKED: ["已拦截", "Blocked"],
  LOCKED: ["已锁定", "Locked"],
  REJECTED: ["已驳回", "Rejected"],
  DISABLED: ["已禁用", "Disabled"],
  SUSPENDED: ["已暂停", "Suspended"],
  REVOKED: ["已吊销", "Revoked"],
  EXPIRED: ["已过期", "Expired"],
  FROZEN: ["已冻结", "Frozen"],
  DELETED: ["已删除", "Deleted"],
};

export function StatusBadge({
  status,
  label,
  className,
  ...props
}: React.HTMLAttributes<HTMLSpanElement> & {
  status: string | null | undefined;
  label?: React.ReactNode;
}) {
  const { tx } = useUiTx();
  const upper = (status ?? "").trim().toUpperCase();
  let variant: "neutral" | "xblue" | "outline" | "success" | "warning" | "danger" =
    "outline";

  if (
    [
      "ONLINE",
      "OK",
      "READY",
      "HEALTHY",
      "SUCCEEDED",
      "SUCCESS",
      "ACTIVE",
      "ENABLED",
      "PUBLISHED",
      "VERIFIED",
      "COMMITTED",
      "DONE",
      "RESOLVED",
      "APPROVED",
      "CONNECTED",
      "NORMAL",
    ].includes(upper)
  ) {
    variant = "success";
  } else if (
    ["RUNNING", "IN_PROGRESS", "LIVE", "ACK", "ACKED", "PROCESSING"].includes(
      upper,
    )
  ) {
    variant = "xblue";
  } else if (
    [
      "WARN",
      "WARNING",
      "PENDING",
      "WAITING_APPROVAL",
      "DRAFT",
      "DEGRADED",
      "SUPPRESSED",
      "DENIED",
      "REFUND",
      "REFUNDED",
      "EXPIRING",
    ].includes(upper)
  ) {
    variant = "warning";
  } else if (
    [
      "FAILED",
      "FAIL",
      "ERROR",
      "CRITICAL",
      "UNHEALTHY",
      "OFFLINE",
      "BLOCKED",
      "LOCKED",
      "REJECTED",
      "DISABLED",
      "SUSPENDED",
      "REVOKED",
      "EXPIRED",
      "FROZEN",
      "DELETED",
    ].includes(upper)
  ) {
    variant = "danger";
  } else if (status) {
    variant = "neutral";
  }

  const mapped = STATUS_LABELS[upper];
  const content =
    label !== undefined
      ? label
      : mapped
        ? tx(mapped[0], mapped[1])
        : (status ?? "—");

  return (
    <Badge variant={variant} className={className} {...props}>
      {variant === "success" && (
        <Check aria-hidden="true" className="h-3 w-3 stroke-[2.5] shrink-0" />
      )}
      {variant === "xblue" && (
        <span
          aria-hidden="true"
          className="h-2 w-2 rounded-full border-[1.75px] border-current shrink-0"
        />
      )}
      {variant === "warning" && (
        <AlertTriangle
          aria-hidden="true"
          className="h-3 w-3 stroke-[2.25] shrink-0"
        />
      )}
      {variant === "danger" && (
        <X aria-hidden="true" className="h-3 w-3 stroke-[2.5] shrink-0" />
      )}
      {content}
    </Badge>
  );
}
