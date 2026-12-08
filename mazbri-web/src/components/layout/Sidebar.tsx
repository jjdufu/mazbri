import { useMemo } from "react";
import { Link, useLocation } from "react-router";
import { ChevronsLeft, ChevronsRight } from "lucide-react";
import { IconButton, Tooltip, cn } from "@/components/ui";
import { LanguageEnum } from "@/enums/appEnum";
import { useT } from "@/locales";
import { useAuthStore } from "@/stores/auth";
import { useWatermarkStore } from "@/stores/watermark";
import {
  getFilteredMenuGroups,
  resolveActiveMenuPath,
} from "./menuConfig";

export interface SidebarProps {
  collapsed: boolean;
  onToggleCollapse?: () => void;
}

export function Sidebar({ collapsed, onToggleCollapse }: SidebarProps) {
  const location = useLocation();
  const { t, locale } = useT();
  const role = useAuthStore((s) => s.info.role);
  const siteName = useWatermarkStore((s) => s.siteName);
  const brandName = siteName.trim() || "Mazbri";
  const brandInitial = brandName.slice(0, 1).toUpperCase() || "M";

  const menuGroups = useMemo(() => getFilteredMenuGroups(role), [role]);
  const activePath = useMemo(
    () => resolveActiveMenuPath(location.pathname),
    [location.pathname],
  );

  const isZh = locale === LanguageEnum.ZH;
  const collapseLabel = collapsed
    ? isZh
      ? "展开导航栏 (⌘B)"
      : "Expand sidebar (⌘B)"
    : isZh
      ? "收起导航栏 (⌘B)"
      : "Collapse sidebar (⌘B)";

  return (
    <aside
      data-testid="app-sidebar"
      data-collapsed={collapsed ? "true" : "false"}
      className={cn(
        "h-full bg-transparent flex flex-col justify-between shrink-0 transition-[width] duration-150 ease-out overflow-y-auto overflow-x-hidden select-none",
        collapsed ? "w-[52px] px-1.5 py-2.5" : "w-[152px] px-2 py-2.5",
      )}
    >
      <div className="space-y-3">
        {/* Sidebar Brand */}
        <div
          className={cn(
            "flex h-9 items-center select-none",
            collapsed ? "justify-center" : "pl-1.5 pr-0.5",
          )}
        >
          <Link
            to="/dashboard"
            className={cn(
              "flex items-center gap-2 min-w-0 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-xblue/45 rounded-md",
              collapsed && "mx-auto justify-center",
            )}
          >
            <span className="inline-flex h-7 w-7 items-center justify-center rounded-md bg-primary text-primary-foreground text-xs font-bold tracking-tight shadow-[0_2px_8px_color-mix(in_srgb,var(--primary)_40%,transparent),inset_0_1px_0_rgba(255,255,255,0.28)] shrink-0">
              {brandInitial}
            </span>
            {!collapsed && (
              <span className="text-[15px] font-semibold tracking-tight text-foreground truncate">
                {brandName}
              </span>
            )}
          </Link>
        </div>

        <nav aria-label={t("menus.mazbri.title")} className="space-y-0.5">
          {menuGroups.map((group, groupIndex) => (
            <div
              key={group.key}
              className={cn(!collapsed && groupIndex > 0 && "pt-3")}
            >
              {collapsed ? (
                groupIndex > 0 && (
                  <div
                    aria-hidden="true"
                    className="mx-1.5 my-2 border-t border-border-subtle"
                  />
                )
              ) : (
                <div className="px-2 pb-1 text-[11px] font-medium text-sidebar-muted tracking-wide truncate">
                  {t(group.titleKey)}
                </div>
              )}

              <ul className="space-y-0.5">
                {group.items.map((item) => {
                  const Icon = item.icon;
                  const isActive = activePath === item.path;
                  const label = t(item.titleKey);
                  return (
                    <li key={item.key}>
                      <Tooltip
                        content={label}
                        side="right"
                        disabled={!collapsed}
                        className={
                          collapsed ? "flex w-full justify-center" : undefined
                        }
                      >
                        <Link
                          to={item.path}
                          data-testid={`nav-item-${item.key}`}
                          aria-label={collapsed ? label : undefined}
                          aria-current={isActive ? "page" : undefined}
                          className={cn(
                            "group relative flex items-center rounded-lg text-[13px] transition-colors duration-150 ease-out cursor-pointer",
                            collapsed
                              ? "h-9 w-9 mx-auto justify-center p-0"
                              : "w-full gap-2 px-2 py-1.5",
                            isActive
                              ? cn(
                                  "bg-white/95 text-xblue font-semibold shadow-[0_1px_3px_rgba(15,23,42,0.06)] dark:bg-white/[0.075] dark:shadow-none before:absolute before:w-[2.5px] before:rounded-full before:bg-primary",
                                  collapsed
                                    ? "before:-left-1.5 before:top-2 before:bottom-2"
                                    : "before:left-1 before:top-2 before:bottom-2",
                                )
                              : "font-medium text-muted-foreground hover:text-foreground hover:bg-nav-hover-bg active:bg-active-bg",
                          )}
                        >
                          <Icon
                            className={cn(
                              "h-4 w-4 shrink-0 transition-colors duration-150",
                              isActive
                                ? "text-xblue"
                                : "text-muted-foreground group-hover:text-xblue",
                            )}
                          />
                          {!collapsed && (
                            <span className="truncate">{label}</span>
                          )}
                        </Link>
                      </Tooltip>
                    </li>
                  );
                })}
              </ul>
            </div>
          ))}
        </nav>
      </div>

      <div className="mt-3 pt-2">
        <div
          className={cn(
            "h-8 select-none flex items-center",
            collapsed ? "justify-center" : "pl-2 pr-0.5 justify-between",
          )}
        >
          {!collapsed && (
            <span
              title={`Mazbri v${__APP_VERSION__}`}
              className="text-[11px] font-mono-tech text-muted-foreground/65"
            >
              {`v${__APP_VERSION__}`}
            </span>
          )}
          {onToggleCollapse && (
            <Tooltip content={collapseLabel} side="right">
              <IconButton
                size="sm"
                onClick={onToggleCollapse}
                aria-label={collapseLabel}
                data-testid="sidebar-collapse-btn"
                className="text-muted-foreground/85 hover:text-foreground"
              >
                {collapsed ? (
                  <ChevronsRight className="h-4 w-4 shrink-0" />
                ) : (
                  <ChevronsLeft className="h-4 w-4 shrink-0" />
                )}
              </IconButton>
            </Tooltip>
          )}
        </div>
      </div>
    </aside>
  );
}
