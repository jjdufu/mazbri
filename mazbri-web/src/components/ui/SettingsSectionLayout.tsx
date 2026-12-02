import React, { useId } from "react";
import { Save } from "lucide-react";
import { cn } from "./cn";
import { Button, Card, InfoHint, PageHeader, Switch } from "./primitives";
import { useUiTx } from "./tx";

export interface StickySaveDockProps {
  dirty: boolean;
  saving?: boolean;
  disabled?: boolean;
  onSave?: () => void;
  onReset?: () => void;
  dirtyLabel?: React.ReactNode;
  cleanLabel?: React.ReactNode;
  saveLabel?: React.ReactNode;
  resetLabel?: React.ReactNode;
  dirtyActions?: React.ReactNode;
  saveTestId?: string;
  resetTestId?: string;
  testId?: string;
  className?: string;
}

/**
 * Unified sticky frosted-glass save dock anchored at bottom-right of detail/settings panels.
 */
export function StickySaveDock({
  dirty,
  saving = false,
  disabled = false,
  onSave,
  onReset,
  dirtyLabel,
  cleanLabel,
  saveLabel,
  resetLabel,
  dirtyActions,
  saveTestId,
  resetTestId,
  testId,
  className,
}: StickySaveDockProps) {
  const { tx } = useUiTx();

  return (
    <div
      data-testid={testId}
      className={cn(
        "sticky bottom-3 z-20 flex justify-end pt-1 pointer-events-none",
        className,
      )}
    >
      <div
        className={cn(
          "pointer-events-auto inline-flex items-center gap-3 rounded-lg border mazbri-glass-popover px-3.5 py-2 text-xs transition-colors",
          dirty ? "border-primary/50" : "border-border-subtle/85",
        )}
      >
        <span
          className={cn(
            dirty ? "font-medium text-foreground" : "text-muted-foreground",
          )}
        >
          {dirty
            ? (dirtyLabel ?? tx("有未保存改动", "Unsaved changes"))
            : (cleanLabel ?? tx("配置已同步", "All changes saved"))}
        </span>
        <div className="flex items-center gap-2">
          {dirtyActions ?? (
            <>
              {dirty && onReset && (
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={saving}
                  onClick={onReset}
                  data-testid={resetTestId}
                >
                  {resetLabel ?? tx("重置", "Reset")}
                </Button>
              )}
              {onSave && (
                <Button
                  type="button"
                  variant="primary"
                  size="sm"
                  loading={saving}
                  disabled={!dirty || disabled}
                  onClick={onSave}
                  data-testid={saveTestId}
                >
                  <Save className="h-3.5 w-3.5" />
                  {saveLabel ?? tx("保存修改", "Save changes")}
                </Button>
              )}
            </>
          )}
        </div>
      </div>
    </div>
  );
}

export interface SettingsSectionLayoutProps {
  title?: React.ReactNode;
  subtitle?: React.ReactNode;
  actions?: React.ReactNode;
  columns?: 1 | 2;
  dirty?: boolean;
  saving?: boolean;
  onSave?: () => void;
  onReset?: () => void;
  dirtyLabel?: React.ReactNode;
  saveLabel?: React.ReactNode;
  resetLabel?: React.ReactNode;
  dirtyActions?: React.ReactNode;
  children: React.ReactNode;
  className?: string;
  testId?: string;
}

export function SettingsSectionLayout({
  title,
  subtitle,
  actions,
  columns = 2,
  dirty = false,
  saving = false,
  onSave,
  onReset,
  dirtyLabel,
  saveLabel,
  resetLabel,
  dirtyActions,
  children,
  className,
  testId,
}: SettingsSectionLayoutProps) {
  return (
    <div data-testid={testId} className={cn("space-y-4 min-w-0", className)}>
      {title && (
        <PageHeader title={title} subtitle={subtitle} actions={actions} />
      )}

      <div
        className={cn(
          "grid gap-4 items-stretch",
          columns === 2 ? "grid-cols-1 md:grid-cols-2" : "grid-cols-1",
        )}
      >
        {children}
      </div>

      {(onSave || (dirty && dirtyActions)) && (
        <StickySaveDock
          dirty={dirty}
          saving={saving}
          onSave={onSave}
          onReset={onReset}
          dirtyLabel={dirtyLabel}
          saveLabel={saveLabel}
          resetLabel={resetLabel}
          dirtyActions={dirtyActions}
        />
      )}
    </div>
  );
}

export interface SettingsSectionCardProps {
  title: React.ReactNode;
  info?: React.ReactNode;
  infoTone?: "muted" | "warning";
  badge?: React.ReactNode;
  icon?: React.ReactNode;
  actions?: React.ReactNode;
  children: React.ReactNode;
  className?: string;
  bodyClassName?: string;
  testId?: string;
}

export function SettingsSectionCard({
  title,
  info,
  infoTone = "muted",
  badge,
  icon,
  actions,
  children,
  className,
  bodyClassName,
  testId,
}: SettingsSectionCardProps) {
  return (
    <Card
      data-testid={testId}
      className={cn("flex flex-col h-full overflow-hidden", className)}
    >
      <div className="flex flex-wrap items-center justify-between gap-3 px-4 pt-4 pb-2 shrink-0">
        <div className="flex items-center gap-2 min-w-0 text-sm font-semibold text-foreground">
          {icon && <span className="shrink-0 text-xblue">{icon}</span>}
          <span className="truncate">{title}</span>
          {badge}
          {info && <InfoHint content={info} tone={infoTone} />}
        </div>
        {actions && (
          <div className="flex flex-wrap items-center gap-2 shrink-0">
            {actions}
          </div>
        )}
      </div>
      <div className={cn("px-4 pb-4 pt-1.5 flex-1 space-y-3.5", bodyClassName)}>
        {children}
      </div>
    </Card>
  );
}

export interface SettingRowProps {
  label: React.ReactNode;
  htmlFor?: string;
  hint?: React.ReactNode;
  hintTone?: "muted" | "warning";
  hintTestId?: string;
  error?: React.ReactNode;
  required?: boolean;
  layout?: "vertical" | "inline";
  dimmed?: boolean;
  children: React.ReactNode;
  className?: string;
}

export function SettingRow({
  label,
  htmlFor,
  hint,
  hintTone = "muted",
  hintTestId,
  error,
  required = false,
  layout = "vertical",
  dimmed = false,
  children,
  className,
}: SettingRowProps) {
  const LabelTag = htmlFor ? "label" : "span";

  if (layout === "inline") {
    return (
      <div
        className={cn(
          "flex items-center justify-between gap-3 min-h-[32px] min-w-0 transition-opacity",
          dimmed && "opacity-50",
          className,
        )}
      >
        <div className="min-w-0 space-y-0.5">
          <div className="inline-flex items-center gap-1.5 min-w-0">
            <LabelTag
              {...(htmlFor ? { htmlFor } : {})}
              className="text-xs font-medium text-foreground/90 leading-snug inline-flex items-center gap-1"
            >
              <span>{label}</span>
              {required && (
                <span aria-hidden="true" className="text-danger-fg">
                  *
                </span>
              )}
            </LabelTag>
            {hint && (
              <InfoHint content={hint} tone={hintTone} testId={hintTestId} />
            )}
          </div>
          {error && (
            <p className="text-[11px] text-danger-fg leading-snug">{error}</p>
          )}
        </div>
        <div className="shrink-0 flex items-center">{children}</div>
      </div>
    );
  }

  return (
    <div
      className={cn(
        "flex flex-col gap-1.5 min-w-0 transition-opacity",
        dimmed && "opacity-50",
        className,
      )}
    >
      <div className="inline-flex items-center gap-1.5 min-w-0">
        <LabelTag
          {...(htmlFor ? { htmlFor } : {})}
          className="text-xs font-medium text-foreground/90 leading-snug inline-flex items-center gap-1"
        >
          <span>{label}</span>
          {required && (
            <span aria-hidden="true" className="text-danger-fg">
              *
            </span>
          )}
        </LabelTag>
        {hint && (
          <InfoHint content={hint} tone={hintTone} testId={hintTestId} />
        )}
      </div>
      <div className="min-w-0">{children}</div>
      {error && (
        <p className="text-[11px] text-danger-fg leading-snug">{error}</p>
      )}
    </div>
  );
}

export interface InlineSwitchProps {
  id?: string;
  label: React.ReactNode;
  hint?: React.ReactNode;
  hintTone?: "muted" | "warning";
  checked: boolean;
  onCheckedChange: (checked: boolean) => void;
  disabled?: boolean;
  tone?: "default" | "warning" | "danger";
  ariaLabel?: string;
  testId?: string;
  className?: string;
}

/**
 * Compact borderless label + optional InfoHint + Switch pair.
 * Keeps the switch tightly coupled to its own label when multiple toggles share a row.
 */
export function InlineSwitch({
  id,
  label,
  hint,
  hintTone = "muted",
  checked,
  onCheckedChange,
  disabled = false,
  tone = "default",
  ariaLabel,
  testId,
  className,
}: InlineSwitchProps) {
  const autoId = useId();
  const switchId = id ?? autoId;
  const computedAriaLabel =
    ariaLabel ?? (typeof label === "string" ? label : undefined);

  return (
    <div
      className={cn(
        "inline-flex items-center gap-2.5 min-h-[28px]",
        disabled && "opacity-50",
        className,
      )}
    >
      <span className="inline-flex items-center gap-1 min-w-0">
        <label
          htmlFor={switchId}
          className={cn(
            "text-xs font-medium select-none whitespace-nowrap",
            disabled ? "cursor-not-allowed" : "cursor-pointer",
            tone === "warning"
              ? "text-warning-fg"
              : tone === "danger"
                ? "text-danger-fg"
                : "text-foreground/90",
          )}
        >
          {label}
        </label>
        {hint && <InfoHint content={hint} tone={hintTone} />}
      </span>
      <Switch
        id={switchId}
        checked={checked}
        disabled={disabled}
        onCheckedChange={onCheckedChange}
        aria-label={computedAriaLabel}
        data-testid={testId}
      />
    </div>
  );
}

export interface SwitchGridItem {
  readonly key: string;
  readonly id?: string;
  readonly label: React.ReactNode;
  readonly hint?: React.ReactNode;
  readonly hintTone?: "muted" | "warning";
  readonly checked: boolean;
  readonly onCheckedChange: (checked: boolean) => void;
  readonly disabled?: boolean;
  readonly tone?: "default" | "warning" | "danger";
  readonly testId?: string;
}

export interface SwitchGridProps {
  items: readonly (SwitchGridItem | null | undefined | false)[];
  columns?: 1 | 2;
  className?: string;
}

/**
 * Strict column-aligned borderless switch grid for Modals, Drawers, and Cards.
 * Aligns every label to its column's left edge and every Switch to its column's right edge,
 * matching adjacent 2-column form inputs pixel-for-pixel.
 */
export function SwitchGrid({
  items,
  columns = 2,
  className,
}: SwitchGridProps) {
  const valid = items.filter((item): item is SwitchGridItem => Boolean(item));
  if (valid.length === 0) return null;

  return (
    <div
      className={cn(
        "grid gap-y-2.5",
        columns === 2 ? "grid-cols-1 sm:grid-cols-2 gap-x-6" : "grid-cols-1",
        className,
      )}
    >
      {valid.map((item) => (
        <SettingRow
          key={item.key}
          htmlFor={item.id}
          label={
            item.tone === "warning" ? (
              <span className="text-warning-fg">{item.label}</span>
            ) : item.tone === "danger" ? (
              <span className="text-danger-fg">{item.label}</span>
            ) : (
              item.label
            )
          }
          hint={item.hint}
          hintTone={item.hintTone}
          dimmed={item.disabled}
          layout="inline"
        >
          <Switch
            id={item.id}
            checked={item.checked}
            disabled={item.disabled}
            onCheckedChange={item.onCheckedChange}
            aria-label={typeof item.label === "string" ? item.label : item.key}
            data-testid={item.testId}
          />
        </SettingRow>
      ))}
    </div>
  );
}
