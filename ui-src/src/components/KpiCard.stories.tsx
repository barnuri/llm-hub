import { expect, fn } from "storybook/test";

import { KpiCard } from "./KpiCard";

import type { Meta, StoryObj } from "@storybook/react-vite";

const meta = {
  title: "Components/KpiCard",
  component: KpiCard,
  args: { label: "Requests today", value: "184" },
} satisfies Meta<typeof KpiCard>;

export default meta;
type Story = StoryObj<typeof meta>;

export const Default: Story = {
  args: { series: [42, 58, 97, 74, 122, 151, 184], sub: "33 more than yesterday", tone: "info" },
  play: async ({ canvas }) => {
    await expect(canvas.getByRole("img", { name: "Requests today, last 7 days" })).toBeVisible();
  },
};

export const Loading: Story = { args: { value: "—", sub: "Loading request counts…" } };
export const LongContent: Story = {
  args: {
    label: "Requests completed across all configured local and remote providers during the current reporting period, including successful fallback attempts and requests routed to a different model after a temporary outage",
  },
};
export const Clickable: Story = {
  args: { onClick: fn() },
  play: async ({ args, canvas, userEvent }) => {
    const button = canvas.getByRole("button", { name: /Requests today/ });
    await userEvent.tab();
    await expect(button).toHaveFocus();
    await userEvent.keyboard("{Enter}");
    await expect(args.onClick).toHaveBeenCalledOnce();
  },
};
export const Empty: Story = { args: { value: "0", sub: "No requests today" } };
export const Error: Story = { args: { value: "—", sub: "Request counts unavailable", tone: "danger" } };
export const Narrow: Story = { ...Default, globals: { viewport: { value: "narrow" } } };
export const Rtl: Story = {
  args: { label: "בקשות היום", sub: "33 יותר מאתמול" },
  globals: { direction: "rtl" },
};
