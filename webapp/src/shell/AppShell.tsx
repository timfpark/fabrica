import { Outlet } from "react-router";
import styles from "./AppShell.module.css";
import { FilterToolbar } from "./FilterToolbar";
import { StalenessBanner } from "./StalenessBanner";
import { TopNavBar } from "./TopNavBar";

export function AppShell() {
  return (
    <div className={styles["shell"]}>
      <TopNavBar />
      <FilterToolbar />
      <StalenessBanner />
      <main className={styles["main"]}>
        <Outlet />
      </main>
    </div>
  );
}
