// Global type declarations for js-yaml loaded via script tag
declare const jsyaml: {
    load(input: string, options?: { schema?: unknown }): any;
    DEFAULT_SCHEMA: { extend(definition: { implicit: unknown[] }): unknown };
    Type: new (tag: string, options:
        | { kind: 'scalar'; resolve: (value: string | null) => boolean; construct: (value: string | null) => unknown }
        | { kind: 'sequence'; resolve: (value: unknown[] | null) => boolean; construct: (value: unknown[] | null) => unknown }
        | { kind: 'mapping'; resolve: (value: Record<string, unknown> | null) => boolean; construct: (value: Record<string, unknown> | null) => unknown }
    ) => unknown;
    types: { timestamp: { resolve: (value: string | null) => boolean } };
    dump(obj: any, options?: { indent?: number; lineWidth?: number; quotingType?: string; forceQuotes?: boolean; sortKeys?: boolean | ((a: string, b: string) => number) }): string;
};
