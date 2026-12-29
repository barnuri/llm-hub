import { describe, expect, test } from "bun:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";

import { Toasts } from "./Toasts";

describe("Toasts a11y", () => {
  test("announces errors assertively and notices politely", () => {
    const html = renderToStaticMarkup(
      createElement(Toasts, {
        items: [
          { id: 1, message: "Saved", isError: false },
          { id: 2, message: "Failed", isError: true },
        ],
      }),
    );
    const [errors = "", notices = ""] = html.split("toasts-notices");

    expect(errors).toContain('aria-live="assertive"');
    expect(errors).toContain('<div class="toast error" role="alert">Failed</div>');
    expect(notices).toContain('aria-live="polite"');
    expect(notices).toContain('<div class="toast">Saved</div>');
  });
});
