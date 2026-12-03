import { useIsMutating, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import type { ComponentType } from "react";
import ClaudeCode from "@lobehub/icons/es/ClaudeCode";
import Codex from "@lobehub/icons/es/Codex";
import OpenCode from "@lobehub/icons/es/OpenCode";
import { Bot } from "lucide-react";
import { runtime } from "@/runtime";

type AgentIcon = ComponentType<{ size?: number | string; "aria-hidden"?: boolean | "true" | "false" }>;

/** One entry per backend `session_monitor::Client` (keys are `Client::name()`). */
export const AGENTS = {
  claude: { name: "Claude Code", icon: ClaudeCode.Color as AgentIcon },
  codex: { name: "Codex CLI", icon: Codex as AgentIcon },
  opencode: { name: "OpenCode", icon: OpenCode as AgentIcon },
  pi: { name: "Pi", icon: Bot as AgentIcon },
} as const;
export type AgentClient = keyof typeof AGENTS;
export type MonitorAction = "enable" | "pause" | "clear";

/** What a client can report; mirrors Rust `session_monitor::Caps`. */
export interface AgentCaps {
  context: boolean;
  cumulative_usage: boolean;
  observed_usage: boolean;
  limits: boolean;
  cache: boolean;
  agents: boolean;
}

export interface AgentConnection {
  client: AgentClient;
  connection: "unconfigured" | "enabled" | "paused" | "cleanup_pending";
  last_report_ms: number | null;
  plugin_version: string | null;
  error: string | null;
  caps: AgentCaps;
}

export const liveSessionQueryKey = ["live-client-sessions"] as const;

export function useAgentMonitor(interval?: number) {
  return useQuery({
    queryKey: [...liveSessionQueryKey, "configuration"],
    queryFn: () => runtime.invoke<AgentConnection[]>("session_monitor_status"),
    refetchInterval: interval,
  });
}

const configureKey = [...liveSessionQueryKey, "configure"] as const;

export function useAgentMonitorBusy() {
  return useIsMutating({ mutationKey: configureKey }) > 0;
}

export function useConfigureAgentMonitor() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationKey: configureKey,
    mutationFn: ({ client, action }: { client: AgentClient; action: MonitorAction }) =>
      runtime.invoke<void>("configure_session_monitor", { client, action }),
    onSettled: () => queryClient.invalidateQueries({ queryKey: liveSessionQueryKey }),
  });
}

export function useAgentVersion(client: AgentClient, enabled: boolean) {
  return useQuery({
    queryKey: ["agent-monitor-version", client],
    queryFn: () => runtime.invoke<string | null>("session_monitor_client_version", { client }),
    staleTime: 30_000,
    enabled,
  });
}
