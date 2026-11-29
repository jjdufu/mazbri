import { createContext, useContext, type ReactNode } from "react";
import { createPortal } from "react-dom";

export interface PageHeaderSlotContextValue {
  readonly hasHost: boolean;
  readonly tabsSlotEl: HTMLDivElement | null;
  readonly slotEl: HTMLDivElement | null;
}

export const PageHeaderSlotContext = createContext<PageHeaderSlotContextValue>({
  hasHost: false,
  tabsSlotEl: null,
  slotEl: null,
});

export interface PageHeaderTabsProps {
  children: ReactNode;
}

export function PageHeaderTabs({ children }: PageHeaderTabsProps) {
  const { hasHost, tabsSlotEl } = useContext(PageHeaderSlotContext);
  if (hasHost) {
    return tabsSlotEl ? createPortal(children, tabsSlotEl) : null;
  }
  return <div className="flex items-center shrink-0">{children}</div>;
}

export interface PageHeaderActionsProps {
  children: ReactNode;
}

export function PageHeaderActions({ children }: PageHeaderActionsProps) {
  const { hasHost, slotEl } = useContext(PageHeaderSlotContext);
  if (hasHost) {
    return slotEl ? createPortal(children, slotEl) : null;
  }
  return <div className="flex items-center justify-end shrink-0">{children}</div>;
}
