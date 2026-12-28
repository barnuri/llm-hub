import { expect } from "storybook/test";

import { Disclosure } from "./Disclosure";

import type { Meta, StoryObj } from "@storybook/react-vite";

const details = "The hub checks for updates once a day.";

const meta = {
  title: "Components/Disclosure",
  component: Disclosure,
  args: { title: "Update checks", children: details },
} satisfies Meta<typeof Disclosure>;

export default meta;
type Story = StoryObj<typeof meta>;

export const Default: Story = {
  play: async ({ args, canvas, userEvent }) => {
    const trigger = canvas.getByRole("button", { name: args.title, expanded: false });
    await expect(canvas.queryByText(details)).not.toBeInTheDocument();
    await userEvent.click(trigger);
    await expect(trigger).toHaveAttribute("aria-expanded", "true");
    await expect(canvas.getByText(details)).toBeVisible();
    await userEvent.click(trigger);
    await expect(trigger).toHaveAttribute("aria-expanded", "false");
    await expect(canvas.queryByText(details)).not.toBeInTheDocument();
  },
};

export const Expanded: Story = {
  play: async ({ args, canvas, userEvent }) => {
    const trigger = canvas.getByRole("button", { name: args.title });
    await userEvent.click(trigger);
    await expect(trigger).toHaveAttribute("aria-expanded", "true");
    await expect(canvas.getByText(String(args.children))).toBeVisible();
  },
};

export const Rtl: Story = {
  play: Expanded.play,
  globals: { direction: "rtl" },
  args: { title: "בדיקת עדכונים", children: "המערכת בודקת אם יש עדכונים פעם ביום." },
};

export const LongContent: Story = {
  args: {
    title: "Check for new model versions, review compatibility with existing routing rules, and compare the latest response times and failure rates for each provider before enabling automatic updates for all profiles",
  },
  play: Expanded.play,
};

export const Narrow: Story = {
  globals: { viewport: { value: "narrow" } },
  args: { title: "Automatic update checks and installation details" },
  play: Expanded.play,
};

export const Keyboard: Story = {
  play: async ({ args, canvas, userEvent }) => {
    const trigger = canvas.getByRole("button", { name: args.title });
    await userEvent.tab();
    await expect(trigger).toHaveFocus();
    await userEvent.keyboard("{Enter}");
    await expect(trigger).toHaveAttribute("aria-expanded", "true");
    await expect(canvas.getByText(details)).toBeVisible();
    await userEvent.keyboard(" ");
    await expect(trigger).toHaveAttribute("aria-expanded", "false");
    await expect(canvas.queryByText(details)).not.toBeInTheDocument();
    await expect(trigger).toHaveFocus();
  },
};
