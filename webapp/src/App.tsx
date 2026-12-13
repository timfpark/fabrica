import { Link, Route, Routes } from "react-router";
import styles from "./App.module.css";

function PlaceholderView() {
  return (
    <section className={styles["card"]} aria-label="Observability status">
      <h1 className={styles["title"]}>Fabrica Observability</h1>
      <p className={styles["subtitle"]}>
        Read-only telemetry dashboard workspace scaffold. Operator views are
        implemented in follow-up milestones.
      </p>
    </section>
  );
}

export function App() {
  return (
    <div className={styles["shell"]}>
      <header className={styles["header"]}>
        <Link to="/" className={styles["brand"]}>
          Fabrica
        </Link>
        <span className={styles["badge"]}>read-only</span>
      </header>
      <main className={styles["main"]}>
        <Routes>
          <Route path="*" element={<PlaceholderView />} />
        </Routes>
      </main>
    </div>
  );
}
