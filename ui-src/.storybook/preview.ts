import "@fontsource/ibm-plex-sans/latin-400.css";
import "@fontsource/ibm-plex-sans/latin-500.css";
import "@fontsource/ibm-plex-sans/latin-600.css";
import "@fontsource/ibm-plex-mono/latin-400.css";
import "@fontsource/ibm-plex-mono/latin-500.css";
import "@fontsource/ibm-plex-mono/latin-600.css";
import "../src/index.css";

import type { Preview } from "@storybook/react-vite";

export default {
  globalTypes: {
    theme: { toolbar: { title: "Theme", items: ["dark", "light"], dynamicTitle: true } },
    direction: { toolbar: { title: "Direction", items: ["ltr", "rtl"], dynamicTitle: true } },
  },
  initialGlobals: { theme: "dark", direction: "ltr" },
  decorators: [
    (Story, { globals }) => {
      document.documentElement.dataset.theme = globals.theme;
      document.documentElement.dir = globals.direction;
      return Story();
    },
  ],
  parameters: {
    backgrounds: { disable: true },
    a11y: { test: "error" },
    viewport: {
      options: {
        narrow: { name: "Narrow", styles: { width: "320px", height: "640px" } },
        phone: { name: "Phone", styles: { width: "390px", height: "844px" } },
        tablet: { name: "Tablet", styles: { width: "768px", height: "1024px" } },
        desktop: { name: "Desktop", styles: { width: "1440px", height: "900px" } },
      },
    },
  },
} satisfies Preview;
