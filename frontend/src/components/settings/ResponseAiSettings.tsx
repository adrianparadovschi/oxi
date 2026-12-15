"use client";

import { useState } from "react";
import { Loader2 } from "lucide-react";
import { toast } from "sonner";
import { useAiSettings, useUpdateAiSettings } from "@/hooks/useAiPreferences";
import { useT } from "@/hooks/useI18n";
import { cn } from "@/lib/utils";

/**
 * Settings → Response AI: the personal "Ollama URL" override for the AI reply
 * assistant. Stored per mailbox (each account has its own SQLite DB on the
 * server); when empty or equal to the server default, the deployment-wide
 * AI_API_URL is used.
 */
export function ResponseAiSettings() {
  const { data: settings, isLoading } = useAiSettings();
  const updateSettings = useUpdateAiSettings();
  const t = useT();
  // null = "follow the server value"; a string = the user's in-progress edit.
  const [edited, setEdited] = useState<string | null>(null);

  if (isLoading) {
    return (
      <div className="flex items-center gap-2 text-sm text-muted-foreground">
        <Loader2 className="size-4 animate-spin" />
        {t("settings.ai.loading")}
      </div>
    );
  }

  if (!settings) return null;

  // Prefill with the personal override, or the server default when there is none.
  const defaultUrl = (settings.default_url ?? "").trim();
  const effective = (settings.ollama_url ?? settings.default_url ?? "").trim();
  const currentValue = edited ?? (settings.ollama_url ?? settings.default_url ?? "");
  const trimmed = currentValue.trim();
  const dirty = trimmed !== effective;
  const hasOverride = Boolean(settings.ollama_url);

  // An empty value or the server default itself means "follow the default"
  // (stored as null), so the field never pins a stale copy of the default.
  const save = (raw: string | null) => {
    const next = (raw ?? "").trim();
    if (next && !/^https?:\/\/\S+$/i.test(next)) {
      toast.error(t("settings.ai.url.invalid"));
      return;
    }
    const payload = next && next !== defaultUrl ? next : null;
    updateSettings.mutate(
      { ollama_url: payload },
      {
        onSuccess: () => {
          toast.success(t("settings.ai.saved"));
          setEdited(null);
        },
        onError: (e) =>
          toast.error(t("settings.ai.saveFailed", { message: e.message })),
      },
    );
  };

  return (
    <div className="max-w-2xl space-y-6">
      <div>
        <h2 className="text-base font-semibold">{t("settings.ai.title")}</h2>
        <p className="mt-0.5 text-sm text-muted-foreground">
          {t("settings.ai.subtitle")}
        </p>
      </div>

      <div className="space-y-3 rounded-lg border border-border p-4">
        <div>
          <div className="text-sm font-medium">{t("settings.ai.url.label")}</div>
          <p className="mt-0.5 text-xs text-muted-foreground">
            {t("settings.ai.url.description")}
          </p>
        </div>

        <input
          type="text"
          value={currentValue}
          onChange={(e) => setEdited(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && dirty && !updateSettings.isPending) save(trimmed);
          }}
          placeholder={defaultUrl || t("settings.ai.url.placeholder")}
          spellCheck={false}
          autoComplete="off"
          className="w-full rounded-md border border-border bg-background px-3 py-2 text-sm outline-none focus:ring-1 focus:ring-primary"
        />

        <div className="flex flex-wrap items-center justify-between gap-2">
          <p className="text-xs text-muted-foreground">
            {hasOverride
              ? t("settings.ai.url.overridden", { url: settings.default_url ?? "—" })
              : t("settings.ai.url.usingDefault")}
          </p>
          <div className="flex items-center gap-2">
            {hasOverride && (
              <button
                type="button"
                onClick={() => {
                  setEdited(defaultUrl);
                  save(null);
                }}
                className="rounded-lg px-3 py-1.5 text-xs font-medium text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
              >
                {t("settings.ai.reset")}
              </button>
            )}
            <button
              type="button"
              onClick={() => save(trimmed)}
              disabled={!dirty || updateSettings.isPending}
              className={cn(
                "inline-flex items-center gap-1.5 rounded-lg px-4 py-2 text-sm font-medium transition-colors",
                "bg-primary text-primary-foreground hover:bg-primary/90",
                "disabled:cursor-not-allowed disabled:opacity-50",
              )}
            >
              {updateSettings.isPending && (
                <Loader2 className="size-3.5 animate-spin" />
              )}
              {updateSettings.isPending
                ? t("settings.ai.saving")
                : t("settings.ai.save")}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
