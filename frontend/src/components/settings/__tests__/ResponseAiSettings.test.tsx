import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { useUiStore } from "@/stores/useUiStore";
import { ResponseAiSettings } from "../ResponseAiSettings";

const { mockUseAiSettings, mockUseUpdateAiSettings, mockMutate, mockToastError, mockToastSuccess } = vi.hoisted(
  () => ({
    mockUseAiSettings: vi.fn(),
    mockUseUpdateAiSettings: vi.fn(),
    mockMutate: vi.fn(),
    mockToastError: vi.fn(),
    mockToastSuccess: vi.fn(),
  }),
);

vi.mock("@/hooks/useAiPreferences", () => ({
  useAiSettings: mockUseAiSettings,
  useUpdateAiSettings: mockUseUpdateAiSettings,
}));

vi.mock("sonner", () => ({
  toast: { error: mockToastError, success: mockToastSuccess },
}));

const DEFAULT_URL = "http://192.168.2.50:11434/v1";

function settings(
  ollama_url: string | null,
  default_url: string | null = DEFAULT_URL,
) {
  return { isLoading: false, data: { ollama_url, default_url } };
}

function inputOf(container: HTMLElement): HTMLInputElement {
  const input = container.querySelector("input");
  if (!input) throw new Error("no input rendered");
  return input as HTMLInputElement;
}

describe("ResponseAiSettings", () => {
  beforeEach(() => {
    mockMutate.mockReset();
    mockToastError.mockReset();
    mockToastSuccess.mockReset();
    mockUseUpdateAiSettings.mockReturnValue({
      mutate: mockMutate,
      isPending: false,
    });
    useUiStore.setState({ locale: "en" });
  });

  afterEach(cleanup);

  it("renders the Response AI title and the Ollama URL label", () => {
    mockUseAiSettings.mockReturnValue(settings(null));
    render(<ResponseAiSettings />);
    expect(screen.getByRole("heading", { name: "Response AI" })).toBeTruthy();
    expect(screen.getByText("Ollama URL")).toBeTruthy();
  });

  it("prefills with the server default when there is no override", () => {
    mockUseAiSettings.mockReturnValue(settings(null));
    const { container } = render(<ResponseAiSettings />);
    expect(inputOf(container).value).toBe(DEFAULT_URL);
    expect(screen.getByText("Using the server default endpoint.")).toBeTruthy();
  });

  it("prefills with the personal override and offers to reset to the default", () => {
    mockUseAiSettings.mockReturnValue(settings("http://mine:11434/v1"));
    const { container } = render(<ResponseAiSettings />);
    expect(inputOf(container).value).toBe("http://mine:11434/v1");
    expect(
      screen.getByText(`Custom endpoint for this mailbox. Server default: ${DEFAULT_URL}`),
    ).toBeTruthy();
    expect(screen.getByRole("button", { name: "Use server default" })).toBeTruthy();
  });

  it("keeps Save disabled while the value matches what is in effect", () => {
    mockUseAiSettings.mockReturnValue(settings(null));
    render(<ResponseAiSettings />);
    expect(
      screen.getByRole("button", { name: "Save" }) as HTMLButtonElement,
    ).toBeTruthy();
    expect((screen.getByRole("button", { name: "Save" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("saves a typed custom URL through the mutation", () => {
    mockUseAiSettings.mockReturnValue(settings(null));
    const { container } = render(<ResponseAiSettings />);
    const input = inputOf(container);
    fireEvent.change(input, { target: { value: "  http://other:11434/v1  " } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(mockMutate).toHaveBeenCalledWith(
      { ollama_url: "http://other:11434/v1" },
      expect.objectContaining({ onSuccess: expect.any(Function) }),
    );
  });

  it("stores null when the typed value equals the server default", () => {
    mockUseAiSettings.mockReturnValue(settings("http://mine:11434/v1"));
    const { container } = render(<ResponseAiSettings />);
    fireEvent.change(inputOf(container), { target: { value: DEFAULT_URL } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(mockMutate).toHaveBeenCalledWith(
      { ollama_url: null },
      expect.objectContaining({ onSuccess: expect.any(Function) }),
    );
  });

  it("rejects an invalid URL without calling the server", () => {
    mockUseAiSettings.mockReturnValue(settings(null));
    const { container } = render(<ResponseAiSettings />);
    fireEvent.change(inputOf(container), { target: { value: "garbage" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(mockMutate).not.toHaveBeenCalled();
    expect(mockToastError).toHaveBeenCalledWith(
      "Enter a valid URL starting with http:// or https://.",
    );
  });
});
