/**
 * JsonSchemaForm tests (ADR-0036 §5): schema-subset rendering, nested
 * objects, arrays, default materialisation, and required-field blocking.
 */
import { useState } from "react";
import { fireEvent, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { renderWithProviders } from "../../test/helpers";
import { i18n } from "../../i18n";
import { JsonSchemaForm } from "./JsonSchemaForm";
import type { JsonSchema, JsonValue } from "./JsonSchemaForm";

function Harness({
  schema,
  onSubmit,
}: {
  schema: JsonSchema;
  onSubmit: (values: Record<string, JsonValue>) => void;
}) {
  const [values, setValues] = useState<Record<string, JsonValue>>({});
  return (
    <JsonSchemaForm schema={schema} values={values} onChange={setValues} onSubmit={onSubmit} />
  );
}

beforeEach(async () => {
  await i18n.changeLanguage("en");
});

describe("JsonSchemaForm", () => {
  it("renders string, enum, number, password, and boolean controls", () => {
    const schema: JsonSchema = {
      type: "object",
      properties: {
        name: { type: "string", title: "Name", default: "bob" },
        mode: { type: "string", title: "Mode", enum: ["fast", "safe"], default: "safe" },
        count: { type: "integer", title: "Count", default: 2 },
        secret: { type: "string", title: "Secret", format: "password" },
        enabled: { type: "boolean", title: "Enabled", default: true },
      },
    };
    renderWithProviders(<Harness schema={schema} onSubmit={vi.fn()} />);

    expect(screen.getByLabelText("Name")).toHaveValue("bob");
    expect(screen.getByLabelText("Mode")).toHaveValue("1");
    expect(screen.getByLabelText("Count")).toHaveValue(2);
    expect(screen.getByLabelText("Secret")).toHaveAttribute("type", "password");
    expect(screen.getByLabelText("Enabled")).toHaveAttribute("aria-pressed", "true");
  });

  it("renders nested objects as recursive fieldsets", () => {
    const schema: JsonSchema = {
      type: "object",
      properties: {
        server: {
          type: "object",
          title: "Server",
          properties: {
            host: { type: "string", title: "Host", default: "localhost" },
            auth: {
              type: "object",
              title: "Auth",
              properties: { token: { type: "string", title: "Token" } },
            },
          },
        },
      },
    };
    renderWithProviders(<Harness schema={schema} onSubmit={vi.fn()} />);

    expect(screen.getByText("Server")).toBeInTheDocument();
    expect(screen.getByLabelText("Host")).toHaveValue("localhost");
    expect(screen.getByText("Auth")).toBeInTheDocument();
    expect(screen.getByLabelText("Token")).toBeInTheDocument();
  });

  it("adds and removes array items", () => {
    const schema: JsonSchema = {
      type: "object",
      properties: {
        tags: { type: "array", title: "Tags", items: { type: "string", title: "Tag" } },
      },
    };
    renderWithProviders(<Harness schema={schema} onSubmit={vi.fn()} />);

    expect(screen.queryByLabelText("Tag")).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "+ Add item" }));
    fireEvent.change(screen.getByLabelText("Tag"), { target: { value: "one" } });
    expect(screen.getByLabelText("Tag")).toHaveValue("one");

    fireEvent.click(screen.getByRole("button", { name: "Remove" }));
    expect(screen.queryByLabelText("Tag")).not.toBeInTheDocument();
  });

  it("materialises schema defaults on submit without user edits", () => {
    const onSubmit = vi.fn();
    const schema: JsonSchema = {
      type: "object",
      properties: {
        name: { type: "string", title: "Name", default: "bob" },
        port: { type: "integer", title: "Port", default: 8080 },
        nested: {
          type: "object",
          title: "Nested",
          properties: { flag: { type: "boolean", title: "Flag", default: true } },
        },
      },
    };
    renderWithProviders(<Harness schema={schema} onSubmit={onSubmit} />);

    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    expect(onSubmit).toHaveBeenCalledTimes(1);
    expect(onSubmit).toHaveBeenCalledWith({
      name: "bob",
      port: 8080,
      nested: { flag: true },
    });
  });

  it("blocks submit and lists missing required fields", () => {
    const onSubmit = vi.fn();
    const schema: JsonSchema = {
      type: "object",
      properties: { name: { type: "string", title: "Name" } },
      required: ["name"],
    };
    renderWithProviders(<Harness schema={schema} onSubmit={onSubmit} />);

    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    expect(onSubmit).not.toHaveBeenCalled();
    expect(screen.getByText("This field is required")).toBeInTheDocument();
  });

  it("degrades gracefully on an unsupported root schema", () => {
    renderWithProviders(
      <Harness schema={{ type: "string", title: "Root" }} onSubmit={vi.fn()} />,
    );
    expect(screen.getByText(/Unsupported field type/)).toBeInTheDocument();
  });
});
