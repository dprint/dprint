import React, { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import { createCustomPlugin, filterPlugins, groupPlugins, type PlaygroundPlugin } from "../plugins";
import "./PluginPicker.css";

const MOBILE_PANEL_MEDIA_QUERY = "(max-width: 640px), (max-height: 500px) and (pointer: coarse)";

export interface PluginPickerProps {
  plugins: PlaygroundPlugin[];
  selectedPluginUrl: string;
  onSelectPluginUrl: (pluginUrl: string) => void;
}

export function PluginPicker({ plugins, selectedPluginUrl, onSelectPluginUrl }: PluginPickerProps) {
  const [isOpen, setIsOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [activeIndex, setActiveIndex] = useState(0);
  const [isCustomMode, setIsCustomMode] = useState(false);
  const [customUrl, setCustomUrl] = useState("");
  const [panelStyle, setPanelStyle] = useState<React.CSSProperties | undefined>();

  const containerRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const searchInputRef = useRef<HTMLInputElement>(null);
  const customInputRef = useRef<HTMLInputElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const optionRefs = useRef<(HTMLButtonElement | null)[]>([]);
  const shouldFocusSearchRef = useRef(false);

  const listboxId = useId();

  const selectedPlugin = useMemo(
    () => plugins.find(p => p.url === selectedPluginUrl) ?? createCustomPlugin(selectedPluginUrl),
    [plugins, selectedPluginUrl],
  );
  const trimmedQuery = query.trim();
  const isSearching = trimmedQuery !== "";
  const filteredPlugins = useMemo(() => filterPlugins(plugins, query), [plugins, query]);
  const groupedPlugins = useMemo(() => groupPlugins(filteredPlugins), [filteredPlugins]);

  const clampedActiveIndex = filteredPlugins.length === 0
    ? -1
    : Math.min(activeIndex, filteredPlugins.length - 1);
  const activeOptionId = clampedActiveIndex >= 0 ? `${listboxId}-option-${clampedActiveIndex}` : undefined;

  const openPicker = useCallback((focusSearch: boolean) => {
    const selectedIndex = plugins.findIndex(p => p.url === selectedPluginUrl);
    shouldFocusSearchRef.current = focusSearch;
    setQuery("");
    setIsCustomMode(false);
    setCustomUrl("");
    setActiveIndex(selectedIndex >= 0 ? selectedIndex : 0);
    setIsOpen(true);
  }, [plugins, selectedPluginUrl]);

  const closePicker = useCallback((returnFocus: boolean) => {
    setIsOpen(false);
    setQuery("");
    setIsCustomMode(false);
    setCustomUrl("");
    setPanelStyle(undefined);
    if (returnFocus) {
      triggerRef.current?.focus();
    }
  }, []);

  const selectPlugin = useCallback((url: string) => {
    const trimmed = url.trim();
    if (trimmed.length === 0) {
      return;
    }
    closePicker(true);
    if (trimmed !== selectedPluginUrl) {
      onSelectPluginUrl(trimmed);
    }
  }, [closePicker, selectedPluginUrl, onSelectPluginUrl]);

  const updatePanelPosition = useCallback(() => {
    if (window.matchMedia(MOBILE_PANEL_MEDIA_QUERY).matches) {
      const visualViewport = window.visualViewport;
      if (visualViewport != null) {
        setPanelStyle({
          top: Math.max(12, Math.round(visualViewport.offsetTop + 12)),
          maxHeight: Math.max(200, Math.round(visualViewport.height - 24)),
        });
      } else {
        setPanelStyle(undefined);
      }
      return;
    }

    const triggerRect = triggerRef.current?.getBoundingClientRect();
    if (triggerRect == null) {
      setPanelStyle(undefined);
      return;
    }

    const margin = 16;
    const panelWidth = Math.min(460, window.innerWidth - margin * 2);
    const overflowRight = triggerRect.left + panelWidth - (window.innerWidth - margin);
    const left = overflowRight > 0 ? Math.max(-triggerRect.left + margin, -overflowRight) : 0;
    const availableBelow = window.innerHeight - triggerRect.bottom - 6 - margin;
    const maxHeight = Math.max(180, Math.min(520, Math.floor(availableBelow)));
    setPanelStyle({ left, maxHeight });
  }, []);

  useEffect(() => {
    if (!isOpen) {
      return;
    }

    updatePanelPosition();

    if (shouldFocusSearchRef.current) {
      searchInputRef.current?.focus();
    }

    const selectedIndex = plugins.findIndex(p => p.url === selectedPluginUrl);
    const frameId = requestAnimationFrame(() => {
      if (selectedIndex >= 0) {
        const optionEl = optionRefs.current[selectedIndex];
        if (listRef.current != null && optionEl != null) {
          scrollOptionIntoView(listRef.current, optionEl, true);
        }
      }
    });

    function onPointerDown(event: PointerEvent) {
      if (containerRef.current != null && !containerRef.current.contains(event.target as Node)) {
        closePicker(false);
      }
    }

    function onFocusIn(event: FocusEvent) {
      if (containerRef.current != null && !containerRef.current.contains(event.target as Node)) {
        closePicker(false);
      }
    }

    function onKeyDown(event: KeyboardEvent) {
      if (event.key === "Escape") {
        event.preventDefault();
        closePicker(true);
      }
    }

    document.addEventListener("pointerdown", onPointerDown);
    document.addEventListener("focusin", onFocusIn);
    document.addEventListener("keydown", onKeyDown);
    window.addEventListener("resize", updatePanelPosition);
    window.visualViewport?.addEventListener("resize", updatePanelPosition);
    window.visualViewport?.addEventListener("scroll", updatePanelPosition);

    return () => {
      cancelAnimationFrame(frameId);
      document.removeEventListener("pointerdown", onPointerDown);
      document.removeEventListener("focusin", onFocusIn);
      document.removeEventListener("keydown", onKeyDown);
      window.removeEventListener("resize", updatePanelPosition);
      window.visualViewport?.removeEventListener("resize", updatePanelPosition);
      window.visualViewport?.removeEventListener("scroll", updatePanelPosition);
    };
  }, [isOpen, plugins, selectedPluginUrl, closePicker, updatePanelPosition]);

  useEffect(() => {
    if (isCustomMode) {
      customInputRef.current?.focus();
    }
  }, [isCustomMode]);

  const onTriggerClick = useCallback(() => {
    if (isOpen) {
      closePicker(false);
    } else {
      // skip autofocus on coarse touch pointers so the soft keyboard doesn't cover the list immediately
      const isTouchPointer = typeof window !== "undefined" && window.matchMedia("(pointer: coarse)").matches;
      openPicker(!isTouchPointer);
    }
  }, [isOpen, closePicker, openPicker]);

  const onTriggerKeyDown = useCallback((event: React.KeyboardEvent<HTMLButtonElement>) => {
    if (!isOpen && (event.key === "ArrowDown" || event.key === "ArrowUp")) {
      event.preventDefault();
      openPicker(true);
    }
  }, [isOpen, openPicker]);

  const onSearchChange = useCallback((event: React.ChangeEvent<HTMLInputElement>) => {
    setQuery(event.target.value);
    setActiveIndex(0);
    if (listRef.current != null) {
      listRef.current.scrollTop = 0;
    }
  }, []);

  const onSearchKeyDown = useCallback((event: React.KeyboardEvent<HTMLInputElement>) => {
    if (event.key === "ArrowDown") {
      event.preventDefault();
      if (filteredPlugins.length === 0) {
        return;
      }
      const nextIndex = (clampedActiveIndex + 1) % filteredPlugins.length;
      setActiveIndex(nextIndex);
      scrollOptionAtIndex(listRef.current, optionRefs.current, nextIndex);
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      if (filteredPlugins.length === 0) {
        return;
      }
      const prevIndex = (clampedActiveIndex - 1 + filteredPlugins.length) % filteredPlugins.length;
      setActiveIndex(prevIndex);
      scrollOptionAtIndex(listRef.current, optionRefs.current, prevIndex);
    } else if (event.key === "Enter") {
      event.preventDefault();
      if (clampedActiveIndex >= 0 && filteredPlugins[clampedActiveIndex] != null) {
        selectPlugin(filteredPlugins[clampedActiveIndex].url);
      } else if (isUrlLike(trimmedQuery)) {
        selectPlugin(trimmedQuery);
      }
    } else if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      closePicker(true);
    }
  }, [filteredPlugins, clampedActiveIndex, selectPlugin, trimmedQuery, closePicker]);

  const onCustomSubmit = useCallback((event: React.FormEvent) => {
    event.preventDefault();
    selectPlugin(customUrl);
  }, [customUrl, selectPlugin]);

  const renderOption = (plugin: PlaygroundPlugin, index: number) => {
    const isSelected = plugin.url === selectedPluginUrl;
    const isActive = index === clampedActiveIndex;
    const swatchClass = getSwatchClassName(plugin.groupKind);

    return (
      <button
        key={plugin.url}
        ref={el => {
          optionRefs.current[index] = el;
        }}
        id={`${listboxId}-option-${index}`}
        type="button"
        role="option"
        aria-selected={isSelected}
        tabIndex={-1}
        className={`pluginPickerOption${isActive ? " active" : ""}${isSelected ? " selected" : ""}`}
        onMouseMove={() => {
          if (activeIndex !== index) {
            setActiveIndex(index);
          }
        }}
        onClick={() => selectPlugin(plugin.url)}
      >
        <span className={swatchClass} aria-hidden="true" />
        <span className="pluginPickerOptionMeta">
          <span className="pluginPickerOptionHeader">
            <span className="pluginPickerOptionName">{plugin.name}</span>
            <span className="pluginPickerOptionRight">
              {plugin.version != null && <span className="pluginPickerOptionVersion">{plugin.version}</span>}
              {isSelected && <span className="pluginPickerOptionCheck" aria-hidden="true">✓</span>}
            </span>
          </span>
          {plugin.ext !== "" && <span className="pluginPickerOptionExt">{plugin.ext}</span>}
        </span>
      </button>
    );
  };

  optionRefs.current.length = filteredPlugins.length;

  return (
    <div className="pluginPicker" ref={containerRef}>
      <button
        ref={triggerRef}
        type="button"
        className={`control pluginPickerTrigger${isOpen ? " open" : ""}`}
        aria-haspopup="listbox"
        aria-expanded={isOpen}
        aria-controls={isOpen ? listboxId : undefined}
        aria-label={`Plugin: ${selectedPlugin.name}`}
        title={selectedPlugin.specifier}
        onClick={onTriggerClick}
        onKeyDown={onTriggerKeyDown}
      >
        <span className={getSwatchClassName(selectedPlugin.groupKind)} aria-hidden="true" />
        <span className="pluginPickerTriggerText">
          <span className="pluginPickerTriggerName">{selectedPlugin.name}</span>
          {selectedPlugin.specifier !== selectedPlugin.name && <span className="pluginPickerTriggerSpecifier">{selectedPlugin.specifier}</span>}
        </span>
        <span className="pluginPickerChevron" aria-hidden="true">▾</span>
      </button>

      {isOpen && (
        <>
          <div className="pluginPickerBackdrop" onClick={() => closePicker(true)} aria-hidden="true" />
          <div className="pluginPickerPanel" style={panelStyle}>
            <div className="pluginPickerMobileHeader">
              <span className="pluginPickerMobileTitle">Plugins</span>
              <button
                type="button"
                className="pluginPickerClose"
                onClick={() => closePicker(true)}
                aria-label="Close plugin picker"
              >
                ×
              </button>
            </div>

            <div className="pluginPickerSearchWrap">
              <input
                ref={searchInputRef}
                type="search"
                role="combobox"
                aria-expanded={true}
                aria-controls={listboxId}
                aria-autocomplete="list"
                aria-activedescendant={activeOptionId}
                aria-label="Search plugins"
                className="pluginPickerSearch"
                value={query}
                onChange={onSearchChange}
                onKeyDown={onSearchKeyDown}
                placeholder="Search plugins…"
                autoComplete="off"
                spellCheck={false}
              />
              {query !== "" && (
                <button
                  type="button"
                  className="pluginPickerSearchClear"
                  aria-label="Clear search"
                  onClick={() => {
                    setQuery("");
                    setActiveIndex(0);
                    searchInputRef.current?.focus();
                  }}
                >
                  ×
                </button>
              )}
            </div>

            <div ref={listRef} id={listboxId} role="listbox" aria-label="Plugins" className="pluginPickerList">
              {filteredPlugins.length === 0
                ? (
                  <div className="pluginPickerEmptyWrap">
                    <p className="pluginPickerEmpty">No plugins match your search.</p>
                    {isUrlLike(trimmedQuery) && (
                      <button
                        type="button"
                        className="pluginPickerUseUrl"
                        onClick={() => selectPlugin(trimmedQuery)}
                      >
                        Load custom URL
                      </button>
                    )}
                  </div>
                )
                : isSearching
                ? (
                  <div className="pluginPickerFlatList">
                    {filteredPlugins.map((plugin, index) => renderOption(plugin, index))}
                  </div>
                )
                : (
                  groupedPlugins.map(group => {
                    const headingId = `${listboxId}-group-${group.id}`;
                    return (
                      <div key={group.id} className="pluginPickerGroup" role="group" aria-labelledby={headingId}>
                        <div id={headingId} className="pluginPickerGroupHeading">
                          {group.heading}
                        </div>
                        <div className="pluginPickerGroupItems">
                          {group.items.map(({ plugin, index }) => renderOption(plugin, index))}
                        </div>
                      </div>
                    );
                  })
                )}
            </div>

            <div className="pluginPickerFooter">
              {isCustomMode
                ? (
                  <form className="pluginPickerCustomForm" onSubmit={onCustomSubmit}>
                    <input
                      ref={customInputRef}
                      type="text"
                      inputMode="url"
                      className="pluginPickerCustomInput"
                      value={customUrl}
                      onChange={e => setCustomUrl(e.target.value)}
                      onKeyDown={e => {
                        if (e.key === "Escape") {
                          e.preventDefault();
                          e.stopPropagation();
                          setIsCustomMode(false);
                          searchInputRef.current?.focus();
                        }
                      }}
                      placeholder="https://…/plugin.wasm"
                      aria-label="Custom Wasm plugin URL"
                      autoComplete="off"
                      spellCheck={false}
                    />
                    <button type="submit" className="pluginPickerCustomSubmit" disabled={customUrl.trim().length === 0}>
                      Load
                    </button>
                    <button
                      type="button"
                      className="pluginPickerCustomCancel"
                      onClick={() => {
                        setIsCustomMode(false);
                        searchInputRef.current?.focus();
                      }}
                      aria-label="Cancel custom URL"
                    >
                      ×
                    </button>
                  </form>
                )
                : (
                  <button
                    type="button"
                    className="pluginPickerCustomToggle"
                    onClick={() => {
                      setIsCustomMode(true);
                      setCustomUrl(isUrlLike(trimmedQuery) ? trimmedQuery : "");
                    }}
                  >
                    Custom Wasm URL…
                  </button>
                )}
            </div>
          </div>
        </>
      )}
    </div>
  );
}

function getSwatchClassName(groupKind: string): string {
  return groupKind === "" ? "pluginPickerSwatch" : "pluginPickerSwatch muted";
}

function isUrlLike(value: string): boolean {
  return /^https?:\/\//i.test(value);
}

function scrollOptionAtIndex(
  listEl: HTMLDivElement | null,
  optionEls: (HTMLButtonElement | null)[],
  index: number,
) {
  if (listEl == null) {
    return;
  }
  if (index === 0) {
    listEl.scrollTop = 0;
    return;
  }
  const optionEl = optionEls[index];
  if (optionEl != null) {
    scrollOptionIntoView(listEl, optionEl, false);
  }
}

// adjusts only the listbox container's scrollTop so navigating doesn't scroll the outer page
function scrollOptionIntoView(listEl: HTMLDivElement, optionEl: HTMLButtonElement, center: boolean) {
  const listRect = listEl.getBoundingClientRect();
  const optionRect = optionEl.getBoundingClientRect();
  const margin = 8;

  if (center) {
    const targetTop = optionRect.top - listRect.top + listEl.scrollTop - (listRect.height - optionRect.height) / 2;
    listEl.scrollTop = Math.max(0, targetTop);
    return;
  }

  if (optionRect.top < listRect.top + margin) {
    listEl.scrollTop -= listRect.top + margin - optionRect.top;
  } else if (optionRect.bottom > listRect.bottom - margin) {
    listEl.scrollTop += optionRect.bottom - (listRect.bottom - margin);
  }
}
