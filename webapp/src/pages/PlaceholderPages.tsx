import { StateNotice } from "../components";

export function NotFoundPage() {
  return (
    <StateNotice
      kind="empty"
      title="View not found"
      description="The requested observability route does not exist. Select one of the navigation tabs above."
    />
  );
}
