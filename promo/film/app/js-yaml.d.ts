// Global type declarations for js-yaml loaded via script tag
declare const jsyaml: {
    load(input: string, options?: { schema?: unknown }): any;
    DEFAULT_SCHEMA: { extend(definition: { implicit: unknown[]; explicit?: unknown[] }): unknown };
    Type: new (tag: string, options:
        | { kind: 'scalar'; multi?: boolean; resolve: (value: string | null) => boolean; construct: (value: string | null, tag?: string) => unknown }
        | { kind: 'sequence'; multi?: boolean; resolve: (value: unknown[] | null) => boolean; construct: (value: unknown[] | null, tag?: string) => unknown }
        | { kind: 'mapping'; multi?: boolean; resolve: (value: Record<string, unknown> | null) => boolean; construct: (value: Record<string, unknown> | null, tag?: string) => unknown }
    ) => unknown;
    types: { timestamp: { resolve: (value: string | null) => boolean } };
    dump(obj: any, options?: { indent?: number; lineWidth?: number; quotingType?: string; forceQuotes?: boolean; sortKeys?: boolean | ((a: string, b: string) => number) }): string;
};
