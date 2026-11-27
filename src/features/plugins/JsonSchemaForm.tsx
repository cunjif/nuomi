import type { ReactNode } from "react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Field, SelectField } from "../../components/ui/Field";
import { Button } from "../../components/ui/Button";

type JsonValue = string | number | boolean | null | JsonValue[] | { [key: string]: JsonValue };

interface JsonSchema {
  type?: string;
  title?: string;
  description?: string;
  default?: JsonValue;
  enum?: JsonValue[];
  format?: string;
  properties?: Record<string, JsonSchema>;
  required?: string[];
  items?: JsonSchema;
}

type Path = Array<string | number>;

interface JsonSchemaFormProps {
  schema: JsonSchema;
  values: Record<string, JsonValue>;
  onChange: (values: Record<string, JsonValue>) => void;
  onSubmit: (values: Record<string, JsonValue>) => void;
  submitting?: boolean;
}

function isObject(v: JsonValue | undefined): v is { [key: string]: JsonValue } {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

/** Immutable nested write, creating intermediate containers as needed. */
function setAtPath(root: JsonValue | undefined, path: Path, next: JsonValue): JsonValue {
  const head = path[0];
  if (head === undefined) return next;
  const rest = path.slice(1);
  if (typeof head === "number") {
    const arr: JsonValue[] = Array.isArray(root) ? [...root] : [];
    arr[head] = setAtPath(arr[head], rest, next);
    return arr;
  }
  const obj: { [key: string]: JsonValue } = isObject(root) ? { ...root } : {};
  obj[head] = setAtPath(obj[head], rest, next);
  return obj;
}

/** Value used when a schema node has no user value: its default, else a type zero. */
function defaultFor(schema: JsonSchema): JsonValue {
  if (schema.default !== undefined) return schema.default;
  switch (schema.type) {
    case "object": {
      const out: { [key: string]: JsonValue } = {};
      for (const [key, prop] of Object.entries(schema.properties ?? {})) {
        out[key] = defaultFor(prop);
      }
      return out;
    }
    case "array":
      return [];
    case "boolean":
      return false;
    case "number":
    case "integer":
      return 0;
    case "string":
      return "";
    default:
      return null;
  }
}

/**
 * Materialises schema defaults into a value tree so an untouched form submits
 * the defaults the user sees rather than an empty object.
 */
function withDefaults(schema: JsonSchema, value: JsonValue | undefined): JsonValue {
  if (schema.type === "object" && schema.properties) {
    const source = isObject(value) ? value : {};
    const out: { [key: string]: JsonValue } = { ...source };
    for (const [key, prop] of Object.entries(schema.properties)) {
      out[key] = out[key] === undefined ? defaultFor(prop) : withDefaults(prop, out[key]);
    }
    return out;
  }
  if (schema.type === "array" && schema.items) {
    const arr = Array.isArray(value) ? value : [];
    return arr.map((item) => withDefaults(schema.items as JsonSchema, item));
  }
  return value === undefined || value === null ? defaultFor(schema) : value;
}

function isEmpty(v: JsonValue | undefined): boolean {
  return v === undefined || v === null || (typeof v === "string" && v.trim() === "");
}

/** Required-field labels that are still empty, recursive over objects/arrays. */
function collectMissing(schema: JsonSchema, value: JsonValue | undefined, prefix: string): string[] {
  if (!isObject(value)) return [];
  const missing: string[] = [];
  for (const [key, prop] of Object.entries(schema.properties ?? {})) {
    const label = prop.title ?? key;
    const pathLabel = prefix === "" ? label : `${prefix}.${label}`;
    const child = value[key];
    if (schema.required?.includes(key) && isEmpty(child)) {
      missing.push(pathLabel);
    }
    if (prop.type === "object") {
      missing.push(...collectMissing(prop, child, pathLabel));
    }
    if (prop.type === "array" && Array.isArray(child) && prop.items) {
      child.forEach((item, index) => {
        missing.push(...collectMissing(prop.items as JsonSchema, item, `${pathLabel}[${index + 1}]`));
      });
    }
  }
  return missing;
}

function UnsupportedField({ type }: { type: string }): ReactNode {
  const { t } = useTranslation();
  return (
    <p className="text-xs italic text-ink-muted/70">
      {t("plugins.unsupportedFieldType", { type })}
    </p>
  );
}

function SchemaNode({
  name,
  schema,
  value,
  path,
  onPatch,
}: {
  name: string;
  schema: JsonSchema;
  value: JsonValue | undefined;
  path: Path;
  onPatch: (path: Path, next: JsonValue) => void;
}): ReactNode {
  const { t } = useTranslation();
  const label = schema.title ?? name;
  const description = schema.description;
  // Show the schema default until the user touches the field, so defaults are
  // visible in the form rather than only materialised at submit time.
  const shown: JsonValue | undefined = value === undefined ? schema.default : value;

  const renderControl = (): ReactNode => {
    if (schema.enum && schema.enum.length > 0) {
      const index = schema.enum.findIndex((opt) => opt === shown);
      return (
        <SelectField
          aria-label={label}
          value={index >= 0 ? String(index) : ""}
          onChange={(e) => {
            const opt = schema.enum?.[Number(e.target.value)];
            onPatch(path, opt ?? null);
          }}
        >
          {index < 0 && <option value="" disabled />}
          {schema.enum.map((opt, i) => (
            <option key={i} value={String(i)}>
              {String(opt)}
            </option>
          ))}
        </SelectField>
      );
    }

    switch (schema.type) {
      case "string":
        return (
          <Field
            aria-label={label}
            type={schema.format === "password" ? "password" : "text"}
            value={typeof shown === "string" ? shown : String(schema.default ?? "")}
            onChange={(e) => onPatch(path, e.target.value)}
          />
        );
      case "number":
      case "integer":
        return (
          <Field
            aria-label={label}
            type="number"
            step={schema.type === "integer" ? 1 : "any"}
            value={typeof shown === "number" ? String(shown) : String(schema.default ?? "")}
            onChange={(e) => {
              if (e.target.value === "") {
                onPatch(path, null);
                return;
              }
              const num =
                schema.type === "integer" ? parseInt(e.target.value, 10) : parseFloat(e.target.value);
              onPatch(path, Number.isNaN(num) ? null : num);
            }}
          />
        );
      case "boolean":
        return (
          <button
            type="button"
            aria-label={label}
            onClick={() => onPatch(path, !(shown === true))}
            aria-pressed={shown === true}
            className={`shrink-0 rounded-full border px-2.5 py-0.5 text-xs focus-visible:ring-2 focus-visible:ring-ink-accent ${
              shown === true ? "border-state-ok/50 text-state-ok" : "border-ink-muted/40 text-ink-muted"
            }`}
          >
            {shown === true ? t("common.enabled") : t("common.disabled")}
          </button>
        );
      case "object": {
        const childValue = isObject(shown) ? shown : {};
        return (
          <fieldset className="flex flex-col gap-3 rounded-[10px] border border-ink-muted/20 p-3">
            <legend className="px-1 text-xs font-medium text-ink-muted">{label}</legend>
            {renderProperties(schema, childValue, path, onPatch)}
          </fieldset>
        );
      }
      case "array": {
        const items = Array.isArray(shown) ? shown : [];
        const itemSchema = schema.items ?? {};
        return (
          <div className="flex flex-col gap-2">
            {items.map((item, index) => (
              <div key={index} className="flex items-start gap-2">
                <div className="min-w-0 flex-1">
                  <SchemaNode
                    name={String(index + 1)}
                    schema={itemSchema}
                    value={item}
                    path={[...path, index]}
                    onPatch={onPatch}
                  />
                </div>
                <button
                  type="button"
                  onClick={() => onPatch(path, items.filter((_, i) => i !== index))}
                  className="shrink-0 rounded-[12px_255px_15px_225px/225px_15px_255px_12px] border border-ink-muted/30 px-2 py-1 text-xs text-ink-muted hover:bg-surface-overlay"
                >
                  {t("plugins.removeItem")}
                </button>
              </div>
            ))}
            <button
              type="button"
              onClick={() => onPatch([...path, items.length], defaultFor(itemSchema))}
              className="self-start rounded-[12px_255px_15px_225px/225px_15px_255px_12px] border border-dashed border-ink-muted/40 px-2 py-1 text-xs text-ink-muted hover:border-ink hover:text-ink"
            >
              + {t("plugins.addItem")}
            </button>
          </div>
        );
      }
      default:
        return <UnsupportedField type={schema.type ?? "unknown"} />;
    }
  };

  return (
    <div className="flex flex-col gap-1">
      {schema.type !== "object" && (
        <label className="text-xs font-medium text-ink">{label}</label>
      )}
      {renderControl()}
      {description && <p className="text-[11px] text-ink-muted/70">{description}</p>}
    </div>
  );
}

function renderProperties(
  schema: JsonSchema,
  values: { [key: string]: JsonValue },
  basePath: Path,
  onPatch: (path: Path, next: JsonValue) => void,
): ReactNode {
  const required = new Set(schema.required ?? []);
  return Object.entries(schema.properties ?? {}).map(([name, prop]) => (
    <div key={name} className="flex flex-col gap-1">
      <SchemaNode
        name={name}
        schema={prop}
        value={values[name]}
        path={[...basePath, name]}
        onPatch={onPatch}
      />
      {required.has(name) && <span className="text-[10px] text-state-danger">*</span>}
    </div>
  ));
}

export function JsonSchemaForm({
  schema,
  values,
  onChange,
  onSubmit,
  submitting = false,
}: JsonSchemaFormProps): ReactNode {
  const { t } = useTranslation();
  const [missing, setMissing] = useState<string[]>([]);

  if (schema.type !== "object" || !schema.properties) {
    return (
      <div className="flex flex-col items-center gap-3 py-8">
        <UnsupportedField type={schema.type ?? "unknown"} />
      </div>
    );
  }

  const handlePatch = (path: Path, next: JsonValue) => {
    const updated = setAtPath(values, path, next);
    onChange(isObject(updated) ? updated : {});
  };

  const handleSubmit = () => {
    const materialised = withDefaults(schema, values);
    const absent = collectMissing(schema, materialised, "");
    setMissing(absent);
    if (absent.length === 0 && isObject(materialised)) {
      onSubmit(materialised);
    }
  };

  return (
    <form
      onSubmit={(e) => {
        e.preventDefault();
        handleSubmit();
      }}
      className="flex flex-col gap-4"
    >
      <div className="flex flex-col gap-3">
        {renderProperties(schema, isObject(values) ? values : {}, [], handlePatch)}
      </div>
      {missing.length > 0 && (
        <div className="rounded-[10px] border border-state-danger/40 px-3 py-2 text-xs text-state-danger">
          <p>{t("plugins.requiredField")}</p>
          <ul className="mt-1 list-inside list-disc">
            {missing.map((label) => (
              <li key={label}>{label}</li>
            ))}
          </ul>
        </div>
      )}
      <div className="flex justify-end gap-2">
        <Button type="submit" variant="solid" size="md" disabled={submitting}>
          {submitting ? t("plugins.saving") : t("plugins.save")}
        </Button>
      </div>
    </form>
  );
}

export type { JsonSchema, JsonValue };
