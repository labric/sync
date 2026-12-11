import { Outlet, useRouter, createFileRoute } from "@tanstack/react-router";
import { useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { getToken } from "@/lib/store";
import { OrganizationButton } from "@/components/organization-button";
import { useHeartbeat } from "@/hooks/useHeartbeat";

export const Route = createFileRoute("/_protected")({
  component: ProtectedLayout,
});

const TOKEN_CHECK_INTERVAL_MS = 60_000;

function ProtectedLayout() {
  const router = useRouter();
  const [isLoading, setIsLoading] = useState(true);
  const [isAuthenticated, setIsAuthenticated] = useState(false);
  
  // Start heartbeat service when component mounts
  useHeartbeat("/api/sync/heartbeat");

  // The Rust side has already cleared the token the server rejected
  useEffect(() => {
    const unlisten = listen("token_rejected", () => {
      setIsAuthenticated(false);
      router.navigate({ to: "/login" });
    });
    return () => {
      unlisten.then((fn) => fn());
    };
  }, [router]);

  useEffect(() => {
    const checkAuth = async () => {
      try {
        const token = await getToken();
        if (token && token.exp && token.exp > Date.now() / 1000) {
          // Token exists and is not expired
          setIsAuthenticated(true);
        } else {
          // No token or token is expired
          console.log("Token invalid or expired, redirecting to login");
          setIsAuthenticated(false);
          router.navigate({ to: "/login" });
          return;
        }
      } catch (error) {
        console.error("Error checking auth:", error);
        setIsAuthenticated(false);
        router.navigate({ to: "/login" });
        return;
      }
      setIsLoading(false);
    };
    checkAuth();
    // The app stays open for weeks, so a token can expire while this screen
    // is up; without a repeat check nothing would ask the user to pair again.
    const interval = setInterval(checkAuth, TOKEN_CHECK_INTERVAL_MS);
    return () => clearInterval(interval);
  }, [router]);

  if (isLoading)
    return (
      <div>
        <header className="container mx-auto p-6 pb-0 max-w-6xl flex justify-between items-center">
          <h1 className="text-2xl font-semibold">Labric Sync</h1>
        </header>
      </div>
    );
  if (!isAuthenticated) return null; // Prevent flash of protected content

  return (
    <>

      {/* simple header */}
      <header className="container mx-auto p-6 pb-0 max-w-6xl flex justify-between items-center">
        <nav className="flex items-center gap-4 justify-between w-full">
          <h1 className="text-2xl font-semibold">Labric Sync</h1>
          <div className="items-center gap-4">
            <OrganizationButton />
          </div>
        </nav>
      </header>
      <Outlet />
    </>
  );
}
