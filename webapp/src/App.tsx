import { Navigate, Route, Routes, useSearchParams } from "react-router";
import { parseFilterState, serializeFilterState } from "./lib/filters";
import { AgentDetailPage } from "./pages/agents/AgentDetailPage";
import { AgentsPage } from "./pages/agents/AgentsPage";
import { FleetPage } from "./pages/fleet/FleetPage";
import { IssueDetailPage } from "./pages/issues/IssueDetailPage";
import { IssuesPage } from "./pages/issues/IssuesPage";
import { KpisPage } from "./pages/kpis/KpisPage";
import { NotFoundPage } from "./pages/PlaceholderPages";
import { AppShell } from "./shell/AppShell";
import { ShellProvider } from "./shell/ShellContext";
import type { StreamConnectionStatus } from "./shell/ShellContext";

export interface AppProps {
  readonly streamStatus?: StreamConnectionStatus;
  readonly onRetryStream?: () => void;
}

function BacklogRedirect() {
  const [searchParams] = useSearchParams();
  const carried = serializeFilterState(parseFilterState(searchParams));
  const query = carried.toString();
  const target = query.length > 0 ? `/kpis?${query}` : "/kpis";
  return <Navigate to={target} replace />;
}

export function App({ streamStatus, onRetryStream }: AppProps = {}) {
  return (
    <ShellProvider
      {...(streamStatus !== undefined ? { streamStatus } : {})}
      {...(onRetryStream !== undefined ? { onRetryStream } : {})}
    >
      <Routes>
        <Route element={<AppShell />}>
          <Route index element={<FleetPage />} />
          <Route path="agents" element={<AgentsPage />} />
          <Route path="agents/:agent" element={<AgentDetailPage />} />
          <Route path="kpis" element={<KpisPage />} />
          <Route path="issues" element={<IssuesPage />} />
          <Route path="issues/:issueNumber" element={<IssueDetailPage />} />
          <Route path="backlog" element={<BacklogRedirect />} />
          <Route path="*" element={<NotFoundPage />} />
        </Route>
      </Routes>
    </ShellProvider>
  );
}
