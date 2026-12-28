import { expect, fn } from "storybook/test";

import { TopList, type TopListItem } from "./TopList";

import type { Meta, StoryObj } from "@storybook/react-vite";

const items: readonly TopListItem[] = [
  { model: "studio/atlas", value: "98%", sub: "120 requests" },
  { model: "local/ember", value: "95%", sub: "84 requests" },
  { model: "studio/iris", value: "91%" },
  { model: "local/birch", value: "87%" },
];

const meta = {
  title: "Components/TopList",
  component: TopList,
  args: { items, empty: "No models ranked yet." },
} satisfies Meta<typeof TopList>;

export default meta;
type Story = StoryObj<typeof meta>;

export const Default: Story = {
  play: async ({ canvas }) => {
    await expect(canvas.getAllByRole("listitem")).toHaveLength(3);
  },
};

export const Empty: Story = { args: { items: [] } };

const longItems: readonly TopListItem[] = Array.from({ length: 50 }, (_, index) => ({
  model: `studio/atlas-${"extendedcontext".repeat(14)}-${index + 1}`,
  value: `${99 - index}%`,
  sub: "Extended context evaluation across multiple languages and document formats",
}));

export const LongContent: Story = {
  args: { items: longItems, limit: longItems.length },
};

export const Rtl: Story = {
  globals: { direction: "rtl" },
  args: {
    items: [
      { model: "studio/atlas", value: "98%", sub: "120 طلبًا" },
      { model: "local/ember", value: "95%", sub: "84 طلبًا" },
    ],
  },
};

export const Narrow: Story = {
  globals: { viewport: { value: "narrow" } },
  args: { items: longItems },
};

export const Copy: Story = {
  args: { onCopy: fn<(text: string) => void>() },
  play: async ({ args, canvas, userEvent }) => {
    const button = canvas.getByRole("button", { name: "Copy studio/atlas" });
    await userEvent.tab();
    await expect(button).toHaveFocus();
    await userEvent.keyboard("{Enter}");
    await expect(args.onCopy).toHaveBeenCalledWith("studio/atlas");
  },
};
