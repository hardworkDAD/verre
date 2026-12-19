import { Combobox } from "@base-ui/react/combobox";
import { CheckIcon, ChevronDownIcon, RotateCcwIcon } from "lucide-react";
import { useEffect, useId, useMemo, useState } from "react";
import { htmlLangTag, useLang, useT } from "~/i18n";
import { isLocalDesktopChrome, listSystemFontFamilies } from "~/lib/desktopChrome";
import { isFontFamilyAvailable, isMonospaceFamily } from "~/lib/fonts";
import { Button } from "../ui/button";
import { Input } from "../ui/primitives";

type FontOption =
  | { kind: "default"; label: string }
  | { kind: "family"; label: string; family: string; custom?: boolean };

const monoCheckCache = new Map<string, boolean>();

function isCachedMonospace(family: string): boolean {
  const hit = monoCheckCache.get(family);
  if (hit !== undefined) return hit;
  const result = isMonospaceFamily(family);
  monoCheckCache.set(family, result);
  return result;
}

function cleanFamilyInput(raw: string): string | null {
  const trimmed = raw.trim().slice(0, 200);
  if (!trimmed || /[\u0000-\u001f\u007f;{}]/.test(trimmed)) return null;
  return trimmed;
}

function optionKey(option: FontOption): string {
  return option.kind === "default" ? "default" : `${option.custom ? "custom" : "family"}:${option.family}`;
}

export function FontPicker({
  labelId,
  value,
  defaultLabel,
  requireMonospace,
  onChange,
  onInvalidChange,
}: {
  labelId: string;
  value: string;
  defaultLabel: string;
  requireMonospace?: boolean;
  onChange: (next: string) => void;
  onInvalidChange?: (invalid: boolean) => void;
}) {
  const t = useT();
  const lang = htmlLangTag(useLang());
  const desktop = isLocalDesktopChrome();
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [families, setFamilies] = useState<string[] | null>(null);
  const [loadFailed, setLoadFailed] = useState(false);
  const valueId = useId();

  useEffect(() => {
    if (!open || !desktop || families !== null) return;
    let active = true;
    setLoadFailed(false);
    void listSystemFontFamilies().then(
      (result) => {
        if (active) setFamilies(result);
      },
      () => {
        if (active) setLoadFailed(true);
      },
    );
    return () => {
      active = false;
    };
  }, [open, desktop, families]);

  const installed = useMemo<FontOption[]>(() => {
    if (!families?.length) return [];
    const seen = new Map<string, string>();
    for (const raw of families) {
      const cleaned = cleanFamilyInput(raw);
      if (!cleaned) continue;
      if (requireMonospace && !isCachedMonospace(cleaned)) continue;
      const key = cleaned.toLowerCase();
      if (!seen.has(key)) seen.set(key, cleaned);
    }
    return [...seen.values()]
      .sort(new Intl.Collator(lang).compare)
      .map((family) => ({ kind: "family", label: family, family }));
  }, [families, lang, requireMonospace]);

  const loading = desktop && families === null && !loadFailed;
  const unavailable = desktop && !loading && (loadFailed || (families?.length ?? 0) === 0);
  const typed = cleanFamilyInput(query);
  const exactInstalled = typed
    ? installed.some((opt) => opt.kind === "family" && opt.family.toLowerCase() === typed.toLowerCase())
    : false;

  const defaultOption: FontOption = { kind: "default", label: defaultLabel };
  const options: FontOption[] = [defaultOption, ...installed];
  if (typed && !exactInstalled) {
    options.unshift({
      kind: "family",
      label: t("settings.fontSaveFamily", { family: typed }),
      family: typed,
      custom: true,
    });
  }

  const selected: FontOption = value ? { kind: "family", label: value, family: value } : defaultOption;
  const inputLabel = t(!desktop || unavailable ? "settings.fontEnterFamily" : "settings.fontSearch");

  return (
    <div className="flex items-center gap-1.5">
      <Combobox.Root<FontOption>
        open={open}
        onOpenChange={(next) => {
          if (next) setQuery("");
          setOpen(next);
        }}
        inputValue={query}
        onInputValueChange={(next) => {
          setQuery(next);
          if (open && next.trim().length > 0) onInvalidChange?.(false);
        }}
        items={options}
        filter={(option, search) => {
          if (option.kind === "family" && option.custom) return true;
          const needle = search.trim().toLowerCase();
          return !needle || option.label.toLowerCase().includes(needle);
        }}
        autoHighlight={!desktop || unavailable}
        value={selected}
        itemToStringLabel={(option) => (option.kind === "default" ? option.label : option.family)}
        isItemEqualToValue={(a, b) =>
          a.kind === b.kind && (a.kind === "default" || (b.kind === "family" && a.family.toLowerCase() === b.family.toLowerCase()))
        }
        onValueChange={(option) => {
          if (!option) return;
          if (option.kind === "default") {
            onInvalidChange?.(false);
            onChange("");
            return;
          }
          const ok = isFontFamilyAvailable(option.family) && (!requireMonospace || isMonospaceFamily(option.family));
          onInvalidChange?.(!ok);
          if (ok) onChange(option.family);
        }}
      >
        <Combobox.Trigger
          aria-labelledby={`${labelId} ${valueId}`}
          render={<Button variant="outline" size="sm" className="w-44 max-w-[calc(100vw-5rem)] justify-between font-normal sm:w-48" />}
        >
          <span id={valueId} className="truncate">{selected.label}</span>
          <Combobox.Icon><ChevronDownIcon className="size-3.5 shrink-0 text-muted-foreground" /></Combobox.Icon>
        </Combobox.Trigger>
        <Combobox.Portal>
          <Combobox.Positioner align="end" sideOffset={4} collisionPadding={8} className="z-[130]">
            <Combobox.Popup
              aria-labelledby={labelId}
              className="dropdown-glass flex max-h-[min(22rem,var(--available-height))] w-72 max-w-[calc(100vw-1rem)] flex-col rounded-lg p-1 shadow-lg outline-none"
            >
              <div className="p-1">
                <Combobox.Input aria-label={inputLabel} placeholder={inputLabel} render={<Input spellCheck={false} />} />
              </div>
              {loading || unavailable ? (
                <p role="status" className="px-2 py-1 text-xs text-muted-foreground">
                  {t(loading ? "settings.fontLoading" : "settings.fontListUnavailable")}
                </p>
              ) : null}
              {!loading ? (
                <Combobox.Empty className="px-2 py-1.5 text-xs text-muted-foreground empty:hidden">
                  {t("settings.fontNoMatches")}
                </Combobox.Empty>
              ) : null}
              <Combobox.List className="min-h-0 overflow-y-auto overscroll-contain">
                {(option: FontOption) => (
                  <Combobox.Item
                    key={optionKey(option)}
                    value={option}
                    className="flex min-h-7 cursor-pointer items-center justify-between gap-2 rounded-sm px-2 py-1 text-sm outline-none data-highlighted:bg-accent data-highlighted:text-accent-foreground"
                  >
                    <span
                      className="truncate"
                      title={option.label}
                      style={option.kind === "family" && !option.custom ? { fontFamily: `"${option.family.replaceAll('"', "")}"` } : undefined}
                    >
                      {option.label}
                    </span>
                    <Combobox.ItemIndicator className="shrink-0">
                      <CheckIcon className="size-3.5" />
                    </Combobox.ItemIndicator>
                  </Combobox.Item>
                )}
              </Combobox.List>
            </Combobox.Popup>
          </Combobox.Positioner>
        </Combobox.Portal>
      </Combobox.Root>
      {value ? (
        <Button
          size="icon-xs"
          variant="ghost-muted"
          aria-label={t("composer.resetDefault")}
          title={t("composer.resetDefault")}
          onClick={() => {
            onInvalidChange?.(false);
            onChange("");
          }}
        >
          <RotateCcwIcon className="size-3.5" />
        </Button>
      ) : null}
    </div>
  );
}
