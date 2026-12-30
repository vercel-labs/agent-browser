"use client";

import { atom } from "jotai";
import { useSetAtom } from "jotai/react";
import { useEffect } from "react";
import { getDashboardApiPath } from "@/lib/dashboard-routes";

/** What the dashboard server lets this UI offer, from `/api/dashboard/config`. */
export interface DashboardConfig {
  engines: string[];
  providers: string[];
  chat: { enabled: boolean; model?: string };
}

export const dashboardConfigStateAtom = atom<DashboardConfig | "loading" | "failed">("loading");

/** Null until the config loads. */
export const dashboardConfigAtom = atom((get) => {
  const state = get(dashboardConfigStateAtom);
  return typeof state === "string" ? null : state;
});

export const loadDashboardConfigAtom = atom(null, async (_get, set) => {
  set(dashboardConfigStateAtom, "loading");
  try {
    const resp = await fetch(getDashboardApiPath("/api/dashboard/config"));
    set(dashboardConfigStateAtom, resp.ok ? await resp.json() : "failed");
  } catch {
    set(dashboardConfigStateAtom, "failed");
  }
});

export function useDashboardConfigSync() {
  const loadConfig = useSetAtom(loadDashboardConfigAtom);

  useEffect(() => {
    loadConfig();
  }, [loadConfig]);
}
