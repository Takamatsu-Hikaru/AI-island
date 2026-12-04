import React from "react";
import ReactDOM from "react-dom/client";
import "./styles/island.css";
import { App } from "./App";
import { JumpOverlay } from "./JumpOverlay";

const isOverlay =
  typeof window !== "undefined" &&
  new URLSearchParams(window.location.search).get("window") === "overlay";

ReactDOM.createRoot(document.getElementById("root")!).render(
  <React.StrictMode>{isOverlay ? <JumpOverlay /> : <App />}</React.StrictMode>
);
