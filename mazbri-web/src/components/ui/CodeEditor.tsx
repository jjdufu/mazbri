import { useEffect, useRef } from "react";
import { defaultKeymap, history, historyKeymap, indentWithTab } from "@codemirror/commands";
import { json } from "@codemirror/lang-json";
import { xml } from "@codemirror/lang-xml";
import {
  bracketMatching,
  foldGutter,
  foldKeymap,
  HighlightStyle,
  StreamLanguage,
  syntaxHighlighting,
} from "@codemirror/language";
import { toml } from "@codemirror/legacy-modes/mode/toml";
import { yaml } from "@codemirror/legacy-modes/mode/yaml";
import { Compartment, EditorState, type Extension } from "@codemirror/state";
import {
  EditorView,
  highlightActiveLine,
  highlightActiveLineGutter,
  keymap,
  lineNumbers,
  placeholder as cmPlaceholder,
} from "@codemirror/view";
import { tags } from "@lezer/highlight";
import { cn } from "./cn";

export type CodeLanguage = "json" | "xml" | "yaml" | "toml" | "text";

export interface CodeEditorProps {
  value: string;
  onChange?: (next: string) => void;
  language?: CodeLanguage;
  readOnly?: boolean;
  variant?: "boxed" | "flush";
  lineWrap?: boolean;
  placeholder?: string;
  minHeight?: string | number;
  maxHeight?: string | number;
  className?: string;
  testId?: string;
}

function getLanguageExtension(language: CodeLanguage): Extension {
  switch (language) {
    case "json":
      return json();
    case "xml":
      return xml();
    case "yaml":
      return StreamLanguage.define(yaml);
    case "toml":
      return StreamLanguage.define(toml);
    default:
      return [];
  }
}

const lightHighlight = HighlightStyle.define([
  { tag: tags.keyword, color: "#4338ca", fontWeight: "600" },
  { tag: [tags.propertyName, tags.attributeName], color: "#0369a1" },
  { tag: [tags.string, tags.special(tags.string)], color: "#047857" },
  { tag: [tags.number, tags.bool, tags.null], color: "#b45309" },
  { tag: tags.comment, color: "#64748b", fontStyle: "italic" },
  { tag: [tags.tagName, tags.typeName], color: "#1d4ed8" },
  { tag: tags.punctuation, color: "#475569" },
]);

const darkHighlight = HighlightStyle.define([
  { tag: tags.keyword, color: "#93b4ff", fontWeight: "600" },
  { tag: [tags.propertyName, tags.attributeName], color: "#7dd3fc" },
  { tag: [tags.string, tags.special(tags.string)], color: "#6ee7b7" },
  { tag: [tags.number, tags.bool, tags.null], color: "#fcd34d" },
  { tag: tags.comment, color: "#94a3b8", fontStyle: "italic" },
  { tag: [tags.tagName, tags.typeName], color: "#a5b4fc" },
  { tag: tags.punctuation, color: "#cbd5e1" },
]);

function isDarkDocument(): boolean {
  if (typeof document === "undefined") return false;
  return document.documentElement.classList.contains("dark");
}

function toCssDimension(v?: string | number): string | undefined {
  if (v === undefined) return undefined;
  return typeof v === "number" ? `${v}px` : v;
}

function createEditorTheme(
  minHeight?: string | number,
  maxHeight?: string | number,
  variant: "boxed" | "flush" = "boxed",
): Extension {
  const minH = variant === "flush" ? "100%" : (toCssDimension(minHeight) ?? "180px");
  const maxH = toCssDimension(maxHeight);

  return EditorView.theme({
    "&": {
      backgroundColor: "transparent",
      color: "var(--foreground)",
      fontSize: "12.5px",
      height: variant === "flush" ? "100%" : "auto",
      fontFamily:
        "ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace",
    },
    ".cm-scroller": {
      minHeight: minH,
      ...(variant === "flush" ? { height: "100%" } : {}),
      ...(maxH ? { maxHeight: maxH } : {}),
      overflow: "auto",
      lineHeight: "1.65",
    },
    ".cm-content": {
      padding: "10px 0",
      caretColor: "var(--primary)",
    },
    ".cm-line": {
      padding: "0 14px",
    },
    ".cm-gutters": {
      backgroundColor: "transparent",
      color: "var(--muted-foreground)",
      borderRight: "1px solid var(--border-subtle)",
      minHeight: minH,
      userSelect: "none",
    },
    ".cm-lineNumbers .cm-gutterElement": {
      padding: "0 10px 0 12px",
      minWidth: "36px",
      fontSize: "11px",
      opacity: "0.62",
      fontVariantNumeric: "tabular-nums",
    },
    ".cm-foldGutter .cm-gutterElement": {
      padding: "0 4px 0 0",
      opacity: "0.55",
    },
    ".cm-activeLineGutter": {
      backgroundColor: "transparent",
      color: "var(--foreground)",
      opacity: "1",
    },
    ".cm-activeLine": {
      backgroundColor: "color-mix(in srgb, var(--primary) 5%, transparent)",
    },
    ".cm-selectionBackground, &.cm-focused .cm-selectionBackground, ::selection":
      {
        backgroundColor: "var(--primary-soft)",
      },
    ".cm-cursor, .cm-dropCursor": {
      borderLeftColor: "var(--primary)",
    },
    ".cm-placeholder": {
      color: "var(--muted-foreground)",
      opacity: "0.75",
    },
    "&.cm-focused": {
      outline: "none",
    },
  });
}

function buildReadOnlyExtensions(readOnly: boolean): Extension {
  return readOnly
    ? [EditorState.readOnly.of(true), EditorView.editable.of(false)]
    : [
        EditorState.readOnly.of(false),
        EditorView.editable.of(true),
        highlightActiveLine(),
        highlightActiveLineGutter(),
      ];
}

export function CodeEditor({
  value,
  onChange,
  language = "text",
  readOnly = false,
  variant = "boxed",
  lineWrap,
  placeholder,
  minHeight = 180,
  maxHeight,
  className,
  testId,
}: CodeEditorProps) {
  const hostRef = useRef<HTMLDivElement | null>(null);
  const viewRef = useRef<EditorView | null>(null);
  const onChangeRef = useRef(onChange);
  onChangeRef.current = onChange;

  const effectiveWrap = lineWrap ?? readOnly;

  const langCompartmentRef = useRef(new Compartment());
  const readOnlyCompartmentRef = useRef(new Compartment());
  const wrapCompartmentRef = useRef(new Compartment());
  const themeCompartmentRef = useRef(new Compartment());
  const highlightCompartmentRef = useRef(new Compartment());
  const placeholderCompartmentRef = useRef(new Compartment());

  const initialConfigRef = useRef({
    value,
    language,
    readOnly,
    variant,
    effectiveWrap,
    minHeight,
    maxHeight,
    placeholder,
  });

  useEffect(() => {
    const host = hostRef.current;
    if (!host) return;
    const init = initialConfigRef.current;

    const state = EditorState.create({
      doc: init.value,
      extensions: [
        lineNumbers(),
        foldGutter(),
        bracketMatching(),
        history(),
        keymap.of([...defaultKeymap, ...historyKeymap, ...foldKeymap, indentWithTab]),
        langCompartmentRef.current.of(getLanguageExtension(init.language)),
        readOnlyCompartmentRef.current.of(
          buildReadOnlyExtensions(init.readOnly),
        ),
        wrapCompartmentRef.current.of(
          init.effectiveWrap ? EditorView.lineWrapping : [],
        ),
        themeCompartmentRef.current.of(
          createEditorTheme(init.minHeight, init.maxHeight, init.variant),
        ),
        highlightCompartmentRef.current.of(
          syntaxHighlighting(isDarkDocument() ? darkHighlight : lightHighlight),
        ),
        placeholderCompartmentRef.current.of(
          init.placeholder ? cmPlaceholder(init.placeholder) : [],
        ),
        EditorView.updateListener.of((update) => {
          if (update.docChanged) {
            onChangeRef.current?.(update.state.doc.toString());
          }
        }),
      ],
    });

    const view = new EditorView({ state, parent: host });
    viewRef.current = view;

    const observer = new MutationObserver(() => {
      view.dispatch({
        effects: highlightCompartmentRef.current.reconfigure(
          syntaxHighlighting(isDarkDocument() ? darkHighlight : lightHighlight),
        ),
      });
    });
    observer.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["class"],
    });

    return () => {
      observer.disconnect();
      view.destroy();
      viewRef.current = null;
    };
  }, []);

  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    const current = view.state.doc.toString();
    if (value !== current) {
      view.dispatch({
        changes: { from: 0, to: current.length, insert: value },
      });
    }
  }, [value]);

  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    view.dispatch({
      effects: langCompartmentRef.current.reconfigure(
        getLanguageExtension(language),
      ),
    });
  }, [language]);

  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    view.dispatch({
      effects: readOnlyCompartmentRef.current.reconfigure(
        buildReadOnlyExtensions(readOnly),
      ),
    });
  }, [readOnly]);

  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    view.dispatch({
      effects: wrapCompartmentRef.current.reconfigure(
        effectiveWrap ? EditorView.lineWrapping : [],
      ),
    });
  }, [effectiveWrap]);

  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    view.dispatch({
      effects: themeCompartmentRef.current.reconfigure(
        createEditorTheme(minHeight, maxHeight, variant),
      ),
    });
  }, [minHeight, maxHeight, variant]);

  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    view.dispatch({
      effects: placeholderCompartmentRef.current.reconfigure(
        placeholder ? cmPlaceholder(placeholder) : [],
      ),
    });
  }, [placeholder]);

  return (
    <div
      ref={hostRef}
      data-testid={testId}
      className={cn(
        "w-full overflow-hidden transition-colors",
        variant === "flush"
          ? "h-full bg-card"
          : "rounded-md border border-control-border bg-control-bg hover:border-border-hover focus-within:bg-card focus-within:border-xblue focus-within:ring-2 focus-within:ring-xblue/25",
        className,
      )}
    />
  );
}
