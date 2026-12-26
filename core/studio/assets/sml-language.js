// SML (State Machine Language) support for the Monaco editor: tokenizer,
// editing rules, snippets and a dark theme. Keywords come from the grammar in
// core/transpiler/src/eztrading.pest.

function registerSml(monaco) {
    monaco.languages.register({ id: 'sml', extensions: ['.sm'], aliases: ['SML'] });

    monaco.languages.setLanguageConfiguration('sml', {
        comments: { lineComment: '//', blockComment: ['/*', '*/'] },
        brackets: [['{', '}'], ['[', ']'], ['(', ')'], ['<', '>']],
        autoClosingPairs: [
            { open: '{', close: '}' }, { open: '[', close: ']' }, { open: '(', close: ')' },
            { open: '"', close: '"', notIn: ['string', 'comment'] },
        ],
        surroundingPairs: [{ open: '{', close: '}' }, { open: '(', close: ')' }, { open: '"', close: '"' }],
        indentationRules: {
            increaseIndentPattern: /^.*\{[^}"']*$/,
            decreaseIndentPattern: /^\s*\}/,
        },
    });

    monaco.languages.setMonarchTokensProvider('sml', {
        keywords: [
            'machine', 'process', 'state', 'goto', 'on', 'enter', 'init', 'launch', 'param', 'let', 'static', 'const', 'transient',
            'event', 'fn', 'class', 'use', 'if', 'else', 'for', 'while', 'loop', 'in', 'return', 'emit', 'break', 'continue',
            'listen', 'record', 'every', 'from', 'at', 'as', 'options', 'signal', 'ref', 'pub', 'mut',
            'builtin', 'continuously', 'enum', 'index', 'top', 'attach',
        ],
        types: [
            'int', 'int8', 'int16', 'int32', 'int64', 'uint8', 'uint16', 'uint32', 'uint64', 'float', 'bool',
            'duration', 'Symbol', 'Ticker', 'Position', 'Account', 'Vec', 'HashMap', 'Map', 'string',
        ],
        constants: ['true', 'false', 'SandBox', 'Tickers', 'AI'],
        units: ['ms', 'milli', 'millis', 'sec', 'secs', 'second', 'seconds', 's', 'min', 'mins', 'minute', 'minutes',
            'hr', 'hrs', 'hour', 'hours', 'day', 'days', 'week', 'weeks', 'month', 'months', 'yr', 'year', 'years'],
        tokenizer: {
            root: [
                [/\{%/, { token: 'string.cpp', next: '@cpp' }],
                [/\/\/.*$/, 'comment'],
                [/\/\*/, { token: 'comment', next: '@comment' }],
                [/"([^"\\]|\\.)*"/, 'string'],
                [/'([^'\\]|\\.)*'/, 'string'],
                [/\d+_[a-z]+/, 'number.duration'],
                [/\d+(\.\d+)?([eE][+-]?\d+)?/, 'number'],
                [/\d{2}:\d{2}(:\d{2})?/, 'number'],
                // `now` is a word only after a goto's target
                [/(goto)(\s+)([A-Z][A-Z0-9_]*)(\s+)(now)\b/, ['keyword', '', 'state-name', '', 'keyword']],
                [/(goto)(\s+)([A-Za-z_]\w*)(\s+)(now)\b/, ['keyword', '', 'identifier', '', 'keyword']],
                [/[A-Za-z_][A-Za-z0-9_]*/, {
                    cases: {
                        '@keywords': 'keyword',
                        '@types': 'type',
                        '@constants': 'constant',
                        '@units': 'keyword.unit',
                        '[A-Z][A-Z0-9_]*$': 'state-name',
                        '@default': 'identifier',
                    },
                }],
                [/[{}()\[\]]/, '@brackets'],
                [/->|=>|::|\.\.=?|[<>=!]=?|&&|\|\||[-+*\/%&|^?:.,;]/, 'operator'],
            ],
            comment: [
                [/[^/*]+/, 'comment'],
                [/\*\//, { token: 'comment', next: '@pop' }],
                [/[/*]/, 'comment'],
            ],
            cpp: [
                [/%\}/, { token: 'string.cpp', next: '@pop' }],
                [/[^%]+/, 'string.cpp'],
                [/%/, 'string.cpp'],
            ],
        },
    });

    const kind = monaco.languages.CompletionItemKind;
    const snippet = monaco.languages.CompletionItemInsertTextRule.InsertAsSnippet;
    const item = (label, detail, insertText) => ({ label, detail, kind: kind.Snippet, insertText, insertTextRules: snippet });
    monaco.languages.registerCompletionItemProvider('sml', {
        provideCompletionItems: () => ({
            suggestions: [
                item('machine', 'a strategy', 'machine ${1:Name} {\n\tparam ${2:equities}: Vec<Symbol> as "${3:Equities}";\n\tparam account: Account = SandBox as "Brokerage Account";\n\n\tinit { launch (${4:watch}(sym), ${5:WAIT}) for sym in ${2:equities}; }\n\n\t$0\n}'),
                item('process', 'a state machine', 'process ${1:watch}(sym: Symbol) every ${2:5 min} {\n\tlisten Tickers[sym];\n\n\tstate ${3:WAIT}: goto ${4:BUY} on ${5:Tickers[sym] < floor};\n\t$0\n}'),
                item('state', 'a state with a guarded transition', 'state ${1:NAME}: goto ${2:NEXT} on ${3:condition};'),
                item('state-now', 'a transition that acts on the same bar', 'state ${1:NAME}: goto ${2:NEXT} now on ${3:condition};'),
                item('state-action', 'a state with an action', 'state ${1:NAME}: goto ${2:NEXT} {\n\t$0\n}'),
                item('state-enter', 'a state that acts once when it is entered', 'state ${1:NAME}: goto ${2:NEXT} on ${3:condition} {\n\ton enter {\n\t\t$0\n\t}\n}'),
                item('param', 'a tunable parameter', 'param ${1:name}: ${2:float} = ${3:1.0} as "${4:Label}";'),
                item('event', 'a reusable condition', 'event ${1:name}(const signal ticker: Ticker, ${2:percent}: float) {\n\t$0\n\treturn true;\n}'),
                item('buy', 'buy shares worth an amount', 'pos = account.buy(sym, ${1:invest} / Tickers[sym].close);'),
                item('sell', 'sell the whole position', 'pos = account.sell(sym, pos.shares);'),
                item('buy_limit', 'rest a buy order at a price; returns an Order', 'order = account.buy_limit(sym, ${1:shares}, ${2:price});'),
                item('sell_limit', 'rest a sell order at a price; returns an Order', 'order = account.sell_limit(sym, ${1:shares}, ${2:price});'),
                item('sell_stop', 'sell once the price falls to a level (stop loss); returns an Order', 'order = account.sell_stop(sym, ${1:shares}, ${2:price});'),
                item('buy_stop', 'buy once the price rises to a level; returns an Order', 'order = account.buy_stop(sym, ${1:shares}, ${2:price});'),
                item('call_option', 'pick a listed call contract; returns its Symbol', '${1:contract} = account.call_option(sym, ${2:strike}, ${3:30 days});'),
                item('put_option', 'pick a listed put contract; returns its Symbol', '${1:contract} = account.put_option(sym, ${2:strike}, ${3:30 days});'),
                item('buy_spread', 'buy one contract and sell another together, for at most a net debit; returns an Order', 'order = account.buy_spread(${1:long}, ${2:short}, ${3:1}, ${4:max_debit});'),
                item('sell_spread', 'sell one contract and buy another together, for at least a net credit; returns an Order', 'order = account.sell_spread(${1:long}, ${2:short}, ${3:1}, ${4:min_credit});'),
                item('days_left', 'days until the option contract stops trading', '${1:contract}.days_left()'),
                item('strike', 'the option contract\'s strike', '${1:contract}.strike()'),
                item('cancel', 'cancel an order', 'account.cancel(${1:order});'),
                item('cancel_all', 'cancel every working order', 'account.cancel_all();'),
                item('cash', 'cash in the account', 'account.cash()'),
                item('equity', 'account equity', 'account.equity()'),
                item('is_filled', 'true once the order has completely filled', '${1:order}.is_filled()'),
                item('is_open', 'true while the order is still working', '${1:order}.is_open()'),
                item('fn', 'a function', 'fn ${1:name}(${2:x}: float) -> float {\n\t$0\n\treturn ${2:x};\n}'),
                item('sma', 'simple moving average over n bars (or a duration)', 'Tickers[${1:sym}].sma(${2:20})'),
                item('ema', 'exponential moving average', 'Tickers[${1:sym}].ema(${2:20})'),
                item('rsi', 'relative strength index, 0 to 100', 'Tickers[${1:sym}].rsi(${2:14})'),
                item('atr', 'average true range', 'Tickers[${1:sym}].atr(${2:14})'),
                item('crosses_above', 'true on the bar where a rises above b', 'crosses_above(${1:Tickers[sym].sma(10)}, ${2:Tickers[sym].sma(30)})'),
                item('div', 'whole-number division, rounded toward zero (/ keeps the fraction)', 'div(${1:a}, ${2:b})'),
                item('Map', 'an empty map of text keys to values', 'let ${1:m} = Map();'),
                item('AI.ask', 'ask AI a question; the fallback is used when AI cannot answer', 'AI.ask("${1:question}", "${2:fallback}")'),
                item('AI.choose', 'ask AI to pick one of a list', 'AI.choose("${1:question}", {${2:"buy", "hold", "sell"}}, "${3:hold}")'),
                item('AI.yes', 'ask AI a yes or no question', 'AI.yes("${1:question}", ${2:false})'),
                item('AI.score', 'ask AI for a number in a range', 'AI.score("${1:question}", ${2:-1}, ${3:1}, ${4:0})'),
                item('AI.json', 'ask AI for named fields; returns a Map', 'AI.json("${1:question}", {${2:"sentiment", "reason"}}, ${3:Map()})'),
            ],
        }),
    });

    monaco.editor.defineTheme('ezt-dark', {
        base: 'vs-dark',
        inherit: true,
        rules: [
            { token: 'keyword', foreground: 'e8914d', fontStyle: 'bold' },
            { token: 'keyword.unit', foreground: 'd7ba7d' },
            { token: 'type', foreground: '4ec9b0' },
            { token: 'constant', foreground: '569cd6' },
            { token: 'state-name', foreground: 'c586c0' },
            { token: 'number', foreground: 'b5cea8' },
            { token: 'number.duration', foreground: 'd7ba7d' },
            { token: 'string', foreground: 'ce9178' },
            { token: 'string.cpp', foreground: '9a9a9a', fontStyle: 'italic' },
            { token: 'comment', foreground: '6a9955' },
        ],
        colors: {
            'editor.background': '#14110f',
            'editor.lineHighlightBackground': '#1d1916',
            'editorLineNumber.foreground': '#5a5048',
            'editorLineNumber.activeForeground': '#e8914d',
        },
    });
}
