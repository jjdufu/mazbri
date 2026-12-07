import { useEffect } from "react";
import { RouterProvider } from "react-router/dom";
import { ToastHost } from "@/components/ui";
import { useThemeStore } from "@/stores/theme";
import { router } from "./router";

export function App() {
  useEffect(() => {
    useThemeStore.getState().applyThemeToDom();
  }, []);

  return (
    <>
      <RouterProvider router={router} />
      <ToastHost />
    </>
  );
}

export default App;
