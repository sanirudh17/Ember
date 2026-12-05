/**
 * The shell: top bar, one scrolled content area, frameless resize strips,
 * and the close dialog.
 *
 * Routing is three local screens kept in the URL query so a browser reload
 * (or the inspector) lands on the same screen.
 */

import { useEffect, useRef, useState } from "react";

import { CloseDialog } from "./components/CloseDialog";
import { ErrorBoundary } from "./components/ErrorBoundary";
import { PageError, PageSkeleton } from "./components/Page";
import { TopBar, type Route } from "./components/TopBar";
import { api, IS_TAURI } from "./lib/api";
import { AppearanceProvider } from "./lib/appearance";
import { useStore } from "./lib/store";
import { AgentsPage } from "./pages/Agents";
import { HomePage } from "./pages/Home";
import { SettingsPage } from "./pages/Settings";

const ROUTES: Route[] = ["awake", "agents", "settings"];
const DIRECTIONS = ["n", "s", "e", "w", "ne", "nw", "se", "sw"] as const;

function routeFromLocation(): Route {
  const query = new URLSearchParams(window.location.search).get("route");

  return (ROUTES as string[]).includes(query ?? "") ? (query as Route) : "awake";
}

export function App() {
  const { snapshot, settings, loading, error, reload } = useStore();
  const [route, setRouteState] = useState<Route>(routeFromLocation);
  const [routeMotion, setRouteMotion] = useState<"none" | "down" | "up">("none");
  const contentRef = useRef<HTMLDivElement | null>(null);
  const ready = Boolean(snapshot && settings);
  const revealed = useRef(false);

  const setRoute = (next: Route) => {
    setRouteState((prev) => {
      if (prev === next) return prev;
      const fromIdx = ROUTES.indexOf(prev);
      const toIdx = ROUTES.indexOf(next);
      setRouteMotion(toIdx > fromIdx ? "down" : "up");
      return next;
    });
  };

  useEffect(() => {
    if (!IS_TAURI || revealed.current || (!ready && loading)) return;
    // Two frames let the theme and the initial surface reach the compositor.
    let cancelled = false;
    let second = 0;
    const first = requestAnimationFrame(() => {
      second = requestAnimationFrame(() => {
        void api.shouldRevealOnLaunch().then((reveal) => {
          if (cancelled) return;
          revealed.current = true;
          if (reveal) {
            void api.showWindow();
          }
        });
      });
    });
    return () => {
      cancelled = true;
      cancelAnimationFrame(first);
      cancelAnimationFrame(second);
    };
  }, [ready, loading]);

  // Auto-hide scrollbars cleanly after 5 seconds of no scrolling.
  useEffect(() => {
    const timers = new WeakMap<Element, number>();
    const markScrolling = (target: Element) => {
      target.classList.add("is-scrolling");
      const prev = timers.get(target);
      if (prev !== undefined) window.clearTimeout(prev);
      const id = window.setTimeout(() => {
        target.classList.remove("is-scrolling");
        timers.delete(target);
      }, 5000);
      timers.set(target, id);
    };
    const onScroll = (event: Event) => {
      if (event.target instanceof Element) markScrolling(event.target);
    };
    const onWheel = () => {
      if (contentRef.current) markScrolling(contentRef.current);
    };
    document.addEventListener("scroll", onScroll, true);
    document.addEventListener("wheel", onWheel, { passive: true });
    return () => {
      document.removeEventListener("scroll", onScroll, true);
      document.removeEventListener("wheel", onWheel);
    };
  }, []);

  // Keep the URL in step so a reload lands on the same screen.
  useEffect(() => {
    const url = new URL(window.location.href);
    if (route === "awake") url.searchParams.delete("route");
    else url.searchParams.set("route", route);
    window.history.replaceState(null, "", url);
  }, [route]);

  // Each screen starts at the top, and lower sections reveal themselves once.
  useEffect(() => {
    if (IS_TAURI) contentRef.current?.scrollTo({ top: 0 });
    else window.scrollTo({ top: 0 });
    if (!ready) return;
    const nodes = Array.from(
      document.querySelectorAll<HTMLElement>("[data-reveal]:not(.is-in)"),
    );
    if (nodes.length === 0) return;
    const observer = new IntersectionObserver(
      (entries) => {
        for (const entry of entries) {
          if (entry.isIntersecting) {
            entry.target.classList.add("is-in");
            observer.unobserve(entry.target);
          }
        }
      },
      { root: IS_TAURI ? contentRef.current : null, rootMargin: "0px 0px -6% 0px" },
    );
    nodes.forEach((node) => observer.observe(node));
    return () => observer.disconnect();
  }, [route, ready]);

  return (
    <AppearanceProvider>
      <div className="app">
        <TopBar route={route} onNavigate={setRoute} />
        <div className="content" ref={contentRef}>
          {!ready ? (
            loading ? (
              <PageSkeleton />
            ) : (
              <PageError message={error ?? "The engine did not answer."} onRetry={reload} />
            )
          ) : (
            <ErrorBoundary>
              <div
                className={`route-pane${route === "awake" && routeMotion !== "none" ? ` route-pane--enter-${routeMotion}` : ""}`}
                hidden={route !== "awake"}
              >
                <HomePage onViewAgents={() => setRoute("agents")} />
              </div>
              <div
                className={`route-pane${route === "agents" && routeMotion !== "none" ? ` route-pane--enter-${routeMotion}` : ""}`}
                hidden={route !== "agents"}
              >
                <AgentsPage />
              </div>
              <div
                className={`route-pane${route === "settings" && routeMotion !== "none" ? ` route-pane--enter-${routeMotion}` : ""}`}
                hidden={route !== "settings"}
              >
                <SettingsPage />
              </div>
            </ErrorBoundary>
          )}
        </div>
        {IS_TAURI && (
          <div className="resize-frame" aria-hidden="true">
            {DIRECTIONS.map((direction) => (
              <div
                key={direction}
                className={`resize-handle resize-handle--${direction}`}
                onMouseDown={() => void api.windowResize(direction)}
              />
            ))}
          </div>
        )}
      </div>
      <CloseDialog />
    </AppearanceProvider>
  );
}
