import { expect } from "storybook/test";

import { Pill } from "./Pill";

import type { Meta, StoryObj } from "@storybook/react-vite";

const meta = {
  title: "Components/Pill",
  component: Pill,
  args: { children: "Idle", dot: true },
  play: async ({ canvas, args }) => {
    await expect(canvas.getByText(String(args.children))).toBeVisible();
  },
} satisfies Meta<typeof Pill>;

export default meta;
type Story = StoryObj<typeof meta>;

export const Default: Story = { args: { dot: false } };

export const LongContent: Story = {
  args: {
    children: "Waiting for provider capacity",
    title: "The provider has reached its request limit for the current window. Requests will use the next available model in the fallback chain until the provider reports enough capacity to accept new requests again.",
  },
};

export const Enabled: Story = {
  args: { tone: "ok", children: "Enabled" },
};

export const Loading: Story = {
  args: { tone: "info", children: "Checking connection…" },
};

export const Warning: Story = {
  args: { tone: "warn", children: "Rate limited" },
};

export const Error: Story = {
  args: { tone: "danger", children: "Provider unreachable" },
};

export const Rtl: Story = {
  args: { tone: "ok", children: "מחובר" },
  globals: { direction: "rtl" },
};

export const Narrow: Story = {
  args: { tone: "warn", children: "Authentication required" },
  globals: { viewport: { value: "narrow" } },
};
