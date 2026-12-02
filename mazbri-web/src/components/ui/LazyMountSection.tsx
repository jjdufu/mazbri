import React, { useEffect, useRef, useState } from "react";
import { cn } from "./cn";

export interface LazyMountSectionProps {
  readonly children: React.ReactNode;
  readonly minHeight?: number | string;
  readonly rootMargin?: string;
  readonly className?: string;
}

/**
 * Defers mounting heavy below-the-fold sections (charts, secondary OLAP panels)
 * until the section scrolls within `rootMargin` of the viewport.
 */
export function LazyMountSection({
  children,
  minHeight = 220,
  rootMargin = "280px 0px",
  className,
}: LazyMountSectionProps) {
  const [mounted, setMounted] = useState<boolean>(
    () => typeof IntersectionObserver === "undefined",
  );
  const hostRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    if (mounted) return;
    const el = hostRef.current;
    if (!el || typeof IntersectionObserver === "undefined") {
      setMounted(true);
      return;
    }
    const io = new IntersectionObserver(
      (entries) => {
        if (entries.some((entry) => entry.isIntersecting)) {
          setMounted(true);
          io.disconnect();
        }
      },
      { rootMargin },
    );
    io.observe(el);
    return () => io.disconnect();
  }, [mounted, rootMargin]);

  if (mounted) {
    return className ? <div className={className}>{children}</div> : <>{children}</>;
  }

  return (
    <div
      ref={hostRef}
      aria-hidden="true"
      style={{
        minHeight: typeof minHeight === "number" ? `${minHeight}px` : minHeight,
      }}
      className={cn("w-full", className)}
    />
  );
}
