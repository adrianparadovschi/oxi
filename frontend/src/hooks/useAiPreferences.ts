"use client";

import { useQuery, useMutation, useQueryClient } from "@tanstack/react-query";
import { apiGet, apiPut } from "@/lib/api";

export interface AiSettings {
  /** Per-user override stored in this mailbox's DB; null = use the server default. */
  ollama_url: string | null;
  /** Server-wide default from the AI_API_URL env var; null = not configured. */
  default_url: string | null;
}

export function useAiSettings() {
  return useQuery({
    queryKey: ["ai-settings"],
    queryFn: () => apiGet<AiSettings>("/settings/ai"),
  });
}

export function useUpdateAiSettings() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (data: { ollama_url: string | null }) =>
      apiPut<AiSettings>("/settings/ai", data),
    onSuccess: (result) => {
      queryClient.setQueryData(["ai-settings"], result);
    },
  });
}
