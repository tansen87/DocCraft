import { useCallback, useRef } from "react";
import { Loader2, Settings } from "lucide-react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { Button } from "@/components/ui/button";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { HeaderActions } from "@/components/header-actions";
import { WindowControls } from "@/components/layout/window-controls";
import { Wordmark } from "@/components/wordmark";
import { useI18n } from "@/i18n";
import { useGlobalTasks } from "@/lib/global-task";
import { useGlassOpacity } from "@/lib/glass-opacity";
import { cn } from "@/lib/utils";

export type WorkspaceTab = "pdftomd" | "imgtomd" | "mdtoexcel" | "settings";

/** Shared segmented-tab trigger styling (no icons; white active card + short underline). */
const HEADER_TAB_CLASS =
  "group relative inline-flex h-7 flex-none items-center justify-center rounded-[7px] border border-transparent px-3.5 text-[13px] font-medium text-muted-foreground transition-colors hover:text-foreground focus-visible:border-ring focus-visible:ring-[3px] focus-visible:ring-ring/50 focus-visible:outline-none data-[state=active]:border-border/60 data-[state=active]:bg-background data-[state=active]:text-foreground data-[state=active]:shadow-[0_1px_2px_rgba(0,0,0,0.08),0_2px_6px_rgba(0,0,0,0.06)] dark:data-[state=active]:border-border dark:data-[state=active]:bg-background dark:data-[state=active]:text-foreground";

interface AppHeaderProps {
  activeTab: WorkspaceTab;
  onTabChange: (tab: WorkspaceTab) => void;
}

export function AppHeader({ activeTab, onTabChange }: AppHeaderProps) {
  const { t } = useI18n();
  const opacity = useGlassOpacity();
  const tasks = useGlobalTasks();
  const dragRef = useRef<{ x: number; y: number; dragging: boolean } | null>(
    null,
  );

  const onDragPointerDown = useCallback((e: React.PointerEvent) => {
    if (e.button !== 0) return;
    dragRef.current = { x: e.clientX, y: e.clientY, dragging: false };
  }, []);

  const onDragPointerMove = useCallback((e: React.PointerEvent) => {
    const d = dragRef.current;
    if (!d || d.dragging) return;
    const dx = Math.abs(e.clientX - d.x);
    const dy = Math.abs(e.clientY - d.y);
    if (dx > 3 || dy > 3) {
      d.dragging = true;
      void getCurrentWindow()
        .startDragging()
        .catch(() => {});
    }
  }, []);

  const onDragPointerUp = useCallback(() => {
    dragRef.current = null;
  }, []);

  const onDragDoubleClick = useCallback(() => {
    void getCurrentWindow()
      .toggleMaximize()
      .catch(() => {});
  }, []);

  return (
    <header
      className="sticky top-0 z-20 glass-panel glass-blur flex h-10 items-center pl-3 pr-2 transition-colors hover:bg-foreground/[0.07]"
      style={{ "--glass-bg-opacity": opacity / 100 } as React.CSSProperties}
    >
      {/* Brand, at the window's left edge. Draggable like the empty strip, so
          the whole bar still moves the window. */}
      <div
        className="flex h-full shrink-0 items-center pr-4"
        onPointerDown={onDragPointerDown}
        onPointerMove={onDragPointerMove}
        onPointerUp={onDragPointerUp}
        onDoubleClick={onDragDoubleClick}
      >
        <Wordmark />
      </div>

      <Tabs
        value={activeTab}
        onValueChange={(v) => onTabChange(v as WorkspaceTab)}
      >
        <TabsList className="h-9 rounded-[11px] border border-border/60 bg-foreground/[0.035] p-[3px] shadow-[inset_0_1px_0_rgba(255,255,255,0.35)] backdrop-blur-md dark:border-border/80 dark:bg-foreground/[0.06] dark:shadow-none">
          <TabsTrigger value="pdftomd" className={HEADER_TAB_CLASS}>
            {t("tabs.pdftomd")}
            <span
              aria-hidden
              className="pointer-events-none absolute bottom-[3px] left-1/2 h-0.5 w-4 -translate-x-1/2 rounded-full bg-foreground opacity-0 transition-opacity group-data-[state=active]:opacity-100"
            />
          </TabsTrigger>
          <TabsTrigger value="imgtomd" className={HEADER_TAB_CLASS}>
            {t("tabs.imgtomd")}
            <span
              aria-hidden
              className="pointer-events-none absolute bottom-[3px] left-1/2 h-0.5 w-4 -translate-x-1/2 rounded-full bg-foreground opacity-0 transition-opacity group-data-[state=active]:opacity-100"
            />
          </TabsTrigger>
          <TabsTrigger value="mdtoexcel" className={HEADER_TAB_CLASS}>
            {t("tabs.mdtoexcel")}
            <span
              aria-hidden
              className="pointer-events-none absolute bottom-[3px] left-1/2 h-0.5 w-4 -translate-x-1/2 rounded-full bg-foreground opacity-0 transition-opacity group-data-[state=active]:opacity-100"
            />
          </TabsTrigger>
        </TabsList>
      </Tabs>

      {/* Running background tasks - click to jump back to that workspace. */}
      {[...tasks.entries()].map(([tab, text]) => (
        <button
          key={tab}
          type="button"
          onClick={() => onTabChange(tab)}
          className="ml-2 flex shrink-0 items-center gap-1.5 rounded-full border bg-card px-2.5 py-1 text-xs text-muted-foreground transition-colors hover:border-primary/40 hover:text-foreground"
        >
          <Loader2 className="size-3 animate-spin" />
          <span className="font-medium">{t(`tabs.${tab}`)}</span>
          {text ? <span className="font-mono">{text}</span> : null}
        </button>
      ))}

      {/* Drag region — fills the remaining space so the header is draggable. */}
      <div
        className="min-w-16 flex-1 self-stretch"
        onPointerDown={onDragPointerDown}
        onPointerMove={onDragPointerMove}
        onPointerUp={onDragPointerUp}
        onDoubleClick={onDragDoubleClick}
      />

      <div className="flex items-center gap-1">
        <HeaderActions />
        {/* Settings lives with the window controls: icon + tooltip instead of
            a fourth tab, keeping the tab strip to the three workspaces. */}
        <Tooltip>
          <TooltipTrigger asChild>
            <Button
              variant="ghost"
              size="icon"
              aria-label={t("tabs.settings")}
              aria-pressed={activeTab === "settings"}
              onClick={() => onTabChange("settings")}
              className={cn(
                activeTab === "settings" &&
                  "bg-foreground/[0.08] text-foreground",
              )}
            >
              <Settings className="size-4" />
            </Button>
          </TooltipTrigger>
          <TooltipContent>{t("tabs.settings")}</TooltipContent>
        </Tooltip>
        <WindowControls />
      </div>
    </header>
  );
}
