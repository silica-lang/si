# Grammar

This chapter is the **normative grammar** of Silica: a single place that states
every syntactic form the `sic` compiler accepts today. It is reconstructed
directly from the hand-written lexer and recursive-descent parser
(`crates/sic/src/lexer.rs`, `crates/sic/src/parser.rs`, `crates/sic/src/ast.rs`),
so it describes what actually compiles — not an aspiration. For the *why* behind
the grammar's shape, read [Syntax & Grammar](../language/syntax.md) first; this
page is the reference you come back to.

A handful of constructs that the prose chapters mention are **not yet parsed**.
They appear here inline, each flagged `(* not yet implemented *)`, so you can see
the intended shape without mistaking it for something that compiles. A recap is
collected in [Not yet in the grammar](#not-yet-in-the-grammar) at the end.

## Notation

The productions use a conventional EBNF:

| Form            | Meaning                                  |
| --------------- | ---------------------------------------- |
| `=`             | defines a rule                           |
| <code>&#124;</code> | alternation (one of)                 |
| `{ x }`         | zero or more `x`                         |
| `[ x ]`         | optional `x`                             |
| `( x )`         | grouping                                 |
| `"kw"`          | a literal terminal (keyword/punctuation) |
| `(* … *)`       | a comment                                |

Grammar blocks are tagged ` ```ebnf ` and render as plain monospace — Silica's
syntax highlighter covers `si` source, not the metasyntax. Terminals are given as
their source spelling.

## Lexical grammar

Whitespace separates tokens and is otherwise insignificant; there is no
preprocessor and no significant newlines. Comments are line (`//`) or block
(`/* … */`); block comments **do not nest** and an unterminated one is an error.

```ebnf
ident      = ( letter | "_" ) { letter | digit | "_" } ;   (* ASCII only *)
letter     = "A"…"Z" | "a"…"z" ;
digit      = "0"…"9" ;
hex_digit  = digit | "a"…"f" | "A"…"F" ;

line_comment  = "//" { any_char_except_newline } ;
block_comment = "/*" { any_char } "*/" ;                    (* non-nesting *)
```

### Literals

```ebnf
int_lit    = dec_int | hex_int ;
dec_int    = digit { digit | "_" } ;                        (* value fits in u64 *)
hex_int    = ( "0x" | "0X" ) hex_digit { hex_digit | "_" } ;

fixed_lit  = digit { digit } ( "." | "v" ) digit { digit } ;
                                                            (* 3.3, 0.5, 3v3 — "." and "v" are equivalent *)

duration_lit = dec_int ( "ns" | "us" | "ms" | "s" ) ;
size_lit     = dec_int ( "K" | "M" | "G" ) ;                (* ×1024, ×1024^2, ×1024^3 bytes *)
freq_lit     = dec_int ( "Hz" | "kHz" | "MHz" | "GHz" ) ;

string_lit = '"' { string_char | escape } '"' ;
escape     = "\" ( "n" | "t" | "r" | "\" | '"' | "0" ) ;    (* the only escapes *)

bool_lit   = "true" | "false" ;
```

Notes that a reader coming from C or Rust should not assume away:

- There is **no floating-point literal token** (`float` values are produced by
  casts and fixed-point), **no binary/octal literal**, and **no numeric type
  suffix** — you write `5`, never `5u8`; width comes from context and `as` casts.
- `0x…` hex takes no unit/suffix. Digit-group separators `_` are allowed in both
  decimal and hex.
- `3v3` and `3.3` lex to the same fixed-point value; the `v` spelling reads
  naturally for voltages.
- Duration, size, and frequency literals are distinct token kinds. In expression
  position a size folds to its byte count, a frequency to its value in Hz, and a
  duration stays a distinct *duration-typed* value (so `now() + 500ms` type-checks
  and `now() + 5` does not — see [Time as a Type](../types/time.md)).

### Keywords

The lexer reserves exactly these words; they can never be identifiers:

```
program device interface board ops op regs config needs states
on every within cell let atomic become when return not and or
fault yields emits as for overlay use implements where at in
comptime safe poll await else if const fn match enum true false exit
```

Many words that look like keywords are **contextual** — matched by the parser only
in a specific position, and otherwise usable as ordinary identifiers and op names.
These include `sim`, `soc`, `memory`, `clocks`, `irqs`, `fpu`, `pinctrl`,
`safe_state`, `safe_policy`, `provides`, `property`, `type`, `priority`,
`overflow`, `coalesce`, `drop_newest`, `retry`, `skip`, `escalate`, `access`,
`side_effect`, `pop_on_read`, `reserved`, `width`, `size`, `region`,
`clock_source`, `irq_line`, `event`, `pinmux`, `pin`, `alt_fn`, `output`,
`input`, `pulling`, `up`, `down`, `drive`, `speed`, `set`, `remove`, `extend`,
`inject`, `expect`, `run`, `until`, `hold`, `reset`, `bus_hang`, `bus_fault`,
`times`, `ok`, `max`, and `std`. Keeping `set`/`remove`/`extend` as identifiers is
deliberate — it lets a device expose `op set(…)` and code call `led.set()`.

## Syntactic grammar

### Modules and items

A source file is a **module**: a flat sequence of top-level items. There is no
`mod`/namespace declaration (a file *is* the module), and no top-level `struct`,
`static`, `trait`, or named `enum`.

```ebnf
module = { item } ;
item   = use_std | const_item | fn_item
       | program | device | board | interface | overlay | sim ;

use_std    = "use" "std" "." ident ;                        (* only `std` may be imported at top level *)
const_item = "const" ident [ ":" type ] "=" expr ;
fn_item    = "fn" ident "(" [ param { "," param } ] ")" [ "->" type ] block ;
param      = ident ":" type ;
```

`fn` items are **pure** functions (parameters and constants only, no suspension,
recursion banned); `const` items are compile-time values usable in expressions,
`for` bounds, and `where` constraints. See
[Control Flow & Functions](../language/control-flow.md).

### Programs

```ebnf
program      = "program" ident "{" { program_item } "}" ;
program_item = use_decl | let_decl | cell_decl | reaction | safe_policy ;

use_decl     = "use" [ "board" ] path "as" ident ;
path         = ident { "." ident } ;
let_decl     = "let" ident [ ":" type ] "=" expr ;
cell_decl    = "cell" ident ":" type [ "=" expr ] ;         (* scalars require the initializer; containers may omit it *)
safe_policy  = "safe_policy" "=" ( "hold" | "reset" ) ;
```

### Reactions

A reaction binds a trigger to a block, with optional priority, deadline, and
fault/overflow dispositions. The two `on …` disposition clauses may appear in
either order. See [The Reactive Model](../language/reactive.md).

```ebnf
reaction        = ( "on" event_ref | "every" duration_lit )
                  [ "priority" int_lit ]                    (* 0..=5 *)
                  [ "within" duration_lit ]
                  { "on" "fault" fault_disp
                  | "on" "overflow" overflow_policy }
                  block ;

event_ref       = ident { "." ident } ;                     (* the last segment is the event name *)
fault_disp      = "retry" [ "(" "max" "=" int_lit ")" ]
                | "skip" | "safe" | "escalate" ;
overflow_policy = "coalesce" | "drop_newest" | "fault" ;
```

### Devices

A device groups register maps, configuration, wiring needs, operations, emitted
events, and state declarations. Every section is optional and may appear at most
once (except `emits` and `provides`, which repeat). See
[Devices, Interfaces & Capabilities](../types/devices.md) and
[Registers & Bit-fields](../types/registers.md).

```ebnf
device         = "device" ident [ "implements" ident { "," ident } ]
                 "{" { device_section } "}" ;
device_section = regs_sec | config_sec | needs_sec | ops_sec
               | emit_decl | states_sec | safe_state | provides_block ;

regs_sec   = "regs" "{" { reg_decl } "}" ;
reg_decl   = ident ":" reg_type "at" int_lit
             [ "access" access_kind ] { reg_mod }
             [ "{" { field_decl [ "," ] } "}" ] ;
reg_type   = "reg8" | "reg16" | "reg32" ;
reg_mod    = "side_effect" | "pop_on_read" | "reserved"
           | "width" "=" int_lit ;                          (* must equal the reg's storage width *)
access_kind = "ro" | "wo" | "rw" | "w1c" | "rc" ;
field_decl = ident ":" ( "bit" "[" int_lit "]"
                       | "field" "[" int_lit ":" int_lit "]" )
             [ "access" access_kind ]
             [ "as" ident ]                                 (* not yet implemented: field-as-enum *)
             [ "=" expr ] ;                                 (* not yet implemented: reset value *)

config_sec   = "config" "{" { config_field } "}" ;
config_field = ident ":" type [ "where" expr ] [ "=" expr ] ;

needs_sec  = "needs" "{" { need_decl } "}" ;
need_decl  = ident ":" ident [ "where" expr ] [ "=" expr ] ;

ops_sec    = "ops" "{" { op_decl } "}" ;
op_decl    = "op" ( ident | "safe" ) "(" [ param { "," param } [ "," ] ] ")"
             [ "when" ident ]
             [ "->" type [ "or" "fault" [ "{" ident { "," ident } "}" ] ] ]
             [ "yields" ]
             ( block | [ ";" ] ) ;                          (* empty body = interface signature *)

emit_decl    = "emits" ident ":" "event" [ "when" expr ] ;
states_sec   = "states" "{" ident { "," ident } "}" ;
safe_state   = "safe_state" "=" ident ;
provides_block = "provides" ident "{" { ident "=" expr [ "," ] } "}" ;
```

### Interfaces

An interface is a named contract: operation signatures (empty bodies), type
aliases, and semantic properties. Type aliases exist **only** here. See
[Composed Devices on a Bus](../language/composition.md).

```ebnf
interface     = "interface" ident "{" { interface_item } "}" ;
interface_item = op_decl
               | "type" ident "=" ident            (* type alias, e.g. `type address = u7` *)
               | "property" ident [ "=" expr ] ;
```

### Boards

A board is a concrete SoC plus its wiring: memory map, clock tree, IRQ lines,
peripheral instances, pin bindings, and pinmux groups. A `name : type` line is a
pin binding when it is followed by `=`, otherwise an instance. See
[Programs, Boards, SoCs & Devices](../language/structure.md).

```ebnf
board       = "board" ident "{" { board_item } "}" ;
board_item  = soc | pinctrl | pin_binding | instance ;

soc         = "soc" ident "{" { soc_section } "}" ;
soc_section = "memory" "{" { region_decl } "}"
            | "clocks" "{" { clock_decl } "}"
            | "irqs"   "{" { irq_decl } "}"
            | "fpu" ;
region_decl = ident ":" "region" "at" int_lit [ "size" ( size_lit | int_lit ) ] ;
clock_decl  = ident ":" "clock_source" "=" expr ;           (* e.g. 8MHz, pll(hse, mul = 84, div = 8) *)
irq_decl    = ident ":" "irq_line" "=" int_lit ;            (* 0..=495 *)

pinctrl     = "pinctrl" "{" { pinmux_def } "}" ;
pinmux_def  = ident ":" "pinmux" "{" { ident "=" pin_spec } "}" ;

pin_binding = ident ":" path "=" pin_spec ;                 (* path is the pin type, e.g. gpio.pin *)
pin_spec    = ident "." "pin" "(" int_lit ")"
              [ "as" pin_dir { pin_attr } ] ;
pin_dir     = "output" | "input" | "alt_fn" "(" int_lit ")" ;   (* alt_fn 0..=15 *)
pin_attr    = "pulling" ( "up" | "down" )
            | "drive" ident
            | "speed" ident ;

instance    = ident ":" ident [ "at" int_lit ]
              [ "{" { inst_section } "}" ] ;
inst_section = "config" "{" { ident "=" expr [ "," ] } "}"
             | "needs"  "{" { ident "=" need_wire [ "," ] } "}" ;
need_wire   = path | int_lit ;
```

### Overlays

A typed, structured patch over a named board. Every edit addresses a **named
path**, never a textual position. See [Typed Overlays](../language/overlays.md).

```ebnf
overlay      = "overlay" ident "for" [ "board" "." ] ident "{" { overlay_edit } "}" ;
overlay_edit = "set" path "=" expr
             | "remove" path
             | "extend" path block ;                        (* not yet implemented: parser rejects `extend` *)
```

### Simulation scripts

A deterministic host-simulation scenario that drives a program: event and fault
injection, assertions, and a virtual-time horizon. See
[The Deterministic Simulator](../tooling/simulator.md).

```ebnf
sim        = "sim" ident "for" ident "{" { sim_stmt } "}" ;
sim_stmt   = "expect" expr "at" duration_lit
           | "inject" "fault" int_lit "at" duration_lit
           | "inject" "bus_hang" [ "times" int_lit ]
           | "inject" "bus_fault" ident [ "times" int_lit ]
           | "inject" event_ref "at" duration_lit
           | "run" "until" duration_lit ;
```

### Statements

Blocks are brace-delimited; **semicolons are optional everywhere** (a `;` after a
statement is accepted but never required).

```ebnf
block = "{" { stmt } "}" ;
stmt  = let_decl
      | "atomic" block
      | if_stmt
      | for_stmt
      | "poll"  expr "within" duration_lit "else" "fault" ident
      | "await" expr "within" duration_lit "else" "fault" ident
      | match_stmt
      | "become" ident
      | "return" [ expr ]
      | "exit" "(" expr ")"
      | reg_write
      | expr ;                                              (* typically a call or assignment *)

if_stmt   = "if" expr block [ "else" ( if_stmt | block ) ] ;
for_stmt  = "for" ident "in" expr ( ".." | "..=" ) expr block ;
                                                            (* bounds are compile-time constants *)
reg_write = ident "{" field_write { "," field_write } "}" ;   (* multi-field single store *)
field_write = ident "=" expr ;

match_stmt = "match" expr "{" { match_arm } "}" ;
match_arm  = match_pat "=>" ( block | stmt ) [ "," ] ;
match_pat  = "_"                                            (* the mandatory wildcard *)
           | "ok" [ ident ]                                 (* success arm, optional binding *)
           | "fault" ident                                 (* a declared fault code *)
           | expr ;                                         (* a literal pattern *)
```

### Expressions

Expressions parse by a fixed precedence ladder. The table lists levels from
**lowest** binding (parsed first / outermost) to **highest**:

| Level | Operators                                             | Associativity |
| ----- | ----------------------------------------------------- | ------------- |
| 1 assignment    | `=`, `+=`, `-=`, `*=`, `/=`                | right         |
| 2 logical or    | `or`                                       | left          |
| 3 logical and   | `and`                                      | left          |
| 4 comparison    | `==` `!=` `<` `<=` `>` `>=`                | none — chaining is an error |
| 5 additive      | `+` `-` (trapping), `+%` `-%` (wrapping), `+\|` `-\|` (saturating) | left |
| 6 multiplicative| `*` `/` `%` (trapping), `*%` (wrapping), `*\|` (saturating) | left |
| 7 unary         | prefix `-`, prefix `not`, postfix `as T`  | —             |
| 8 postfix       | `.field`, `.method(args)`, `f(args)`, `?` | left          |
| 9 primary       | identifier, literals, `( expr )`           | —             |

Comparison is **non-associative**: `a < b < c` is a hard parse error — write
`a < b and b < c`. The cast `as T` binds tighter than any binary operator, so
`a + b as u8` parses as `a + (b as u8)`. The trapping/wrapping/saturating
arithmetic distinction is core to the [number model](../types/numbers.md).

```ebnf
expr    = assign ;
assign  = logic_or [ ( "=" | "+=" | "-=" | "*=" | "/=" ) assign ] ;
logic_or  = logic_and { "or" logic_and } ;
logic_and = compare { "and" compare } ;
compare = additive [ ( "==" | "!=" | "<" | "<=" | ">" | ">=" ) additive ] ;
additive = multiplic { ( "+" | "-" | "+%" | "+|" | "-%" | "-|" ) multiplic } ;
multiplic = unary { ( "*" | "/" | "%" | "*%" | "*|" ) unary } ;
unary   = "-" unary
        | "not" unary
        | postfix { "as" type } ;
postfix = primary { "." ident [ call_args ]
                  | call_args
                  | "?" } ;
call_args = "(" [ arg { "," arg } [ "," ] ] ")" ;
arg     = ident "=" expr                                    (* named argument, e.g. mul = 84 *)
        | expr ;
primary = ident | int_lit | fixed_lit | duration_lit | size_lit
        | freq_lit | string_lit | bool_lit | "(" expr ")" ;
```

There are **no bitwise or shift operators** (`&` `|` `^` `<<` `>>`) and no bitwise
compound assignment (`|=`, `&=`, …): those characters are recognized by the lexer
but the expression grammar never consumes them. Bit-level work is expressed
through typed register fields instead — see
[Registers & Bit-fields](../types/registers.md).

### Types

```ebnf
type = "(" ")"                                              (* unit *)
     | "bytes"
     | "fixed" "<" int_lit "," int_lit ">"
     | "buffer" "<" expr ">"
     | "array" "<" type "," expr ">"
     | "ring"  "<" type "," expr ">"
     | "pool"  "<" type "," expr ">"
     | "enum" "{" ident { "," ident } "}"                  (* anonymous inline enum *)
     | ident ;                                              (* u8…u64, s8…s64, bool, float, or a device/interface name *)
```

Scalar type names (`u8`…`u64`, `s8`…`s64`, `bool`, `float`) are **not keywords** —
they are ordinary identifiers resolved by name during type-checking, alongside
device and interface names. Bounded containers (`ring`, `buffer`, `array`, `pool`)
are covered in [Bounded Containers](../types/containers.md).

## Not yet in the grammar

These forms are described elsewhere in the docs or reserved in the lexer, but the
parser does **not** accept them today. They are flagged `(* not yet implemented *)`
above and listed here so the boundary is unambiguous:

- **Bitwise & shift operators** `& | ^ << >>` and their compound assignments
  (`|=`, `&=`, …). The `&` `|` `^` `!` `#` characters are lexed but unused.
- **`#` attributes** — no attribute production exists anywhere.
- **`comptime` / `comptime_fn`** — `comptime` is a reserved word but is never
  parsed; use `const` and pure `fn`.
- **Register field `as <Enum>` and `= <reset>`** — a field is only
  `bit[n]` / `field[hi:lo]` plus an optional `access`.
- **`overlay … extend`** — the parser explicitly rejects `extend`; use `set` /
  `remove`.
- **Endianness accessors (`.le` / `.be`) and checked narrowing casts** — planned;
  see `docs/DESIGN.md`.

When any of these lands, this chapter is the file to update — it is meant to track
the parser exactly.
