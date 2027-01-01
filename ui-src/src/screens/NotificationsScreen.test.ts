import { describe, expect, test } from "bun:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";

import type { HubNotification } from "../lib/types";
import { NotificationCard } from "./NotificationsScreen";

const item: HubNotification = {
  id: "x",
  kind: "advisory",
  source: "cache",
  severity: "critical",
  title: "Broken prompt cache",
  body: "",
  profile: null,
  model: null,
  rule: null,
  diff: null,
  actions: ["dismiss"],
  status: "pending",
  created_ms: 0,
  updated_ms: 0,
  result: null,
  muted: false,
};

const noop = () => {};

function markup(linked: boolean): string {
  return renderToStaticMarkup(
    createElement(NotificationCard, {
      item,
      linked,
      busy: false,
      confirming: false,
      muting: false,
      onApprove: noop,
      onCancelApprove: noop,
      onConfirmApprove: noop,
      onDismiss: noop,
      onToggleMute: noop,
      onMute: noop,
    }),
  );
}

describe("notification deep link", () => {
  test("highlights the card that ?id= names", () => {
    expect(markup(true)).toContain("notification-card linked");
    expect(markup(true)).toContain('aria-current="true"');
  });

  test("leaves other cards plain", () => {
    expect(markup(false)).not.toContain("linked");
    expect(markup(false)).not.toContain("aria-current");
  });
});
