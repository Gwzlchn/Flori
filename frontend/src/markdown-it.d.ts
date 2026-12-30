// markdown-it ships no types. This declares only what MarkdownView uses.
declare module "markdown-it" {
  class Token {
    constructor(type: string, tag: string, nesting: number);
    readonly type: string;
    readonly tag: string;
    content: string;
    children: Token[] | null;
    attrGet(name: string): string | null;
    attrSet(name: string, value: string): void;
  }
  interface Delim {
    can_open: boolean;
    can_close: boolean;
    length: number;
  }
  class InlineState {
    readonly src: string;
    readonly posMax: number;
    scanDelims(start: number, canSplitWord: boolean): Delim;
  }
  interface Renderer {
    readonly rules: { image: Rule; [name: string]: Rule };
    renderInlineAsText(tokens: Token[], options: unknown, env: unknown): string;
  }
  type Rule = (tokens: Token[], index: number, options: unknown, env: unknown, self: Renderer) => string;
  interface CoreState {
    readonly tokens: Token[];
    readonly env: unknown;
    readonly Token: typeof Token;
  }

  export default class MarkdownIt {
    constructor(options?: Readonly<{ html?: boolean; linkify?: boolean; typographer?: boolean }>);
    readonly renderer: Renderer;
    readonly core: { ruler: { push(name: string, rule: (state: CoreState) => void): void } };
    readonly inline: { State: typeof InlineState };
    readonly utils: {
      escapeHtml(text: string): string;
      isWhiteSpace(code: number): boolean;
      isMdAsciiPunct(code: number): boolean;
      isPunctCharCode(code: number): boolean;
    };
    render(source: string, env?: unknown): string;
    use<T>(plugin: (md: MarkdownIt, options?: T) => unknown, options?: T): this;
  }
}
