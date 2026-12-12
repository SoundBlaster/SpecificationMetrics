# Specification liveness contract

This contract defines liveness classification for named Specification
declarations. Counting rule v9 implements conservative subsets for Python and
Rust, including their declaration markers. Counting rule v12 adds a bounded
Swift runtime-use resolver. Declaration markers are described in the
[declaration marker contract](declaration-marker-contract.md).

## Unit and source boundary

The unit is one recognized named Specification declaration, identified by a
resolved symbol within a language module or crate. Anonymous factory sites
such as `PredicateSpec { ... }` remain counted at their source location; this
contract does not try to prove that their containing function executes.

Only runtime uses from the measured `application` source set establish a use.
References that occur only in tests, examples, generated files, vendored
frameworks, or explicitly excluded files do not keep an application
Specification live. The use search crosses files only when imports and module
ownership resolve to the declaration.

## Status rules

Each named declaration receives exactly one status:

| Status | Rule | Effect on `S / U` |
| --- | --- | --- |
| `live` | At least one resolved runtime use, including construction, a class base, passing the value to a Specification evaluator/combinator, runtime `isinstance`/`issubclass` checks, class patterns, or an explicit runtime registry/factory value. | Count the declaration in `S`. |
| `dead` | No resolved runtime use, the complete owning module/target is in scope, the symbol is not externally visible, and no unresolved dynamic lookup could refer to it. | Exclude the declaration from `S`. Its internal decision sites remain excluded from `U`. |
| `unknown` | Visibility, source completeness, symbol resolution, reflection, dynamic lookup, macros, or another supported uncertainty prevents proving either status. | Keep the declaration in `S` conservatively and mark the report provisional until reviewed. |

Text in comments and strings, type-only annotations, and references that only
declare the Specification itself are not runtime uses. A test-only reference
does not change a `dead` result. A statically registered factory is a runtime
use even when a later dispatcher selects it by a dynamic key. A dynamic lookup
with no complete, resolvable registry makes every plausible target `unknown`;
it never proves a target dead.

The closed-world boundary must be explicit and complete for the owning
Python package, Swift target, or Rust crate. A source-role manifest alone does
not prove that external consumers are absent. Public or exported declarations
remain `unknown` unless the measurement explicitly establishes a closed-world
boundary for them. Parse errors, unresolved imports, or unassigned source files
that could contain uses also force `unknown`.

## Language-specific evidence

| Language | Named declaration | Resolved runtime use | Externally visible or dynamic cases |
| --- | --- | --- | --- |
| Python | A class recognized through a Specification base class or the versioned class marker. | Resolve imports/aliases across the measured package; count construction or passing the class/instance to a known evaluator, combinator, or explicit registry. | A non-private importable class, a package export such as `__all__`, `getattr`/`globals` lookup, or unresolved plugin loading is `unknown` unless closed-world evidence resolves it. |
| Swift | A class or struct conforming to a recognized Specification protocol or the `SpecificationMetricV1` marker. | Resolve a same-target local constructor and application through a direct instance `isSatisfiedBy(_:)` call with an explicitly typed input. | Unresolved ownership, reflection, registration, or absence of supported evidence leaves liveness `unknown`. |
| Rust | A type with a recognized Specification trait implementation or the versioned marker trait. | Resolve crate/module paths; count value construction, passing the value to evaluation/composition, or an explicit static factory registration. | Public library API, incomplete crate/target membership, unresolved macro-generated registration, or runtime plugin lookup is `unknown` unless closed-world evidence resolves it. |

## Report and fixture requirements

Reports should expose live, dead, and unknown declaration counts separately,
along with the affected symbols and evidence. `S` is the number of live plus
unknown declarations; only confirmed dead declarations are removed. Any
unknown liveness result makes the ratio provisional. Keep existing decision
candidate accounting intact: branches inside every recognized Specification
body, including a dead one, remain outside `U`.

The current Python implementation recognizes named classes declared through a
Specification base or the typed `__specmetrics_specification__` marker,
`from` imports,
aliased and unaliased module imports, and static `from`-import re-export chains
within the measured source set. It counts direct and parameterized generic
constructor calls, statically resolved class bases, class-level factory calls, a bounded list of Specification
consumers, runtime class checks and patterns, static registry values, and
explicit registration calls. Public names,
shadowed or conflicting bindings, unresolved same-name imports, wildcard
imports, dynamic lookups, parse/scope-incomplete scans, and declarations outside
an explicit closed-world manifest remain `unknown`. Assignment-based exports
and dynamic `__getattr__` re-exports are not resolved; a module-level
`__getattr__` hook or computed `__all__` keeps potentially affected
declarations `unknown`. Cyclic re-export resolution is also `unknown`.
Python v9 also discovers module-level subclasses transitively through resolved
native/marker bases, including aliases, import-based re-exports and generic
bases. The same binding checks guard discovery and inheritance liveness:
conditional, duplicate, rebound or dynamically resolved bases cannot silently
establish `live` or exclude descendant branches from `U`. A resolved inheritance
edge is a use of the base class even if no direct base constructor appears.
Nested/function-local class discovery and dynamic class factories remain outside
this ancestry subset. This does not prove that a subclass is ever instantiated;
each newly discovered class receives its own conservative liveness result.

Rust liveness resolves the scanner's conventional crate/module ownership for
recognized trait implementations. It confirms runtime uses through local
construction, fully qualified crate/module paths, call arguments, and known
static `inventory::submit!` or `linkme::distributed_slice!` registrations.
Public types, wildcard/grouped imports, type-only references, unresolved
trait-object lookups, ambiguous same-name types, macro references outside those static
registries, incomplete scans, incomplete source-role boundaries, and
declarations without an explicit closed-world manifest remain `unknown`. A
private declaration is eligible for `dead` only when the selected source set
resolves it under a conventional crate root such as `lib.rs` or `main.rs`.
These cases must not be inferred `dead`. Rust
`#[path]` ownership that the module resolver cannot map is likewise unknown.
Swift v12 resolves top-level, non-generic structs with a single direct
`Specification` conformance inside a
conventional SwiftPM `Sources/<Target>/` application cohort. It requires the
selected target's literal `Package.swift` and all Swift files in that target,
including file names hidden by scanner ignore rules. Target declarations
support the `name` and `dependencies` labels. Resources, exclusions, alternate
manifests, and symlinks in the target leave its ownership unresolved. A
single resolvable nominal declaration and exactly one instance
`isSatisfiedBy(_:)` implementation returning a resolved `Swift.Bool` are
required.
The constructor must be the synthesized zero-argument initializer of a
struct whose members are limited to methods and static properties. Explicit
initializers, extensions of the
type, competing extension initializers or evaluators, and attributes or
macro invocations in the target leave the affected use unresolved. Class
inheritance and marker-only conformances also remain unresolved.

In a supported function, the resolver follows a simple local
`let rule = Rule()` to a direct `rule.isSatisfiedBy(value)` call.
The input parameter or local binding must have the same explicit, plain
type on both sides. Variadic parameters, modifiers such as `inout`, and
implicitly unwrapped optionals leave the use unresolved. Its name must resolve to one shared nominal declaration in the
target or to the Swift standard library. A `Swift.` qualifier must be
unshadowed; an unqualified standard library type requires both files to avoid
other module imports. File-local aliases, selective imports, and generic
bindings can make the identity unresolved. The call must serve as a direct
`if` or returned ternary condition, or be returned directly by a function with
a resolved `Swift.Bool` result. The report records one use with its
location and the constructor location. Passing a method reference to
`Optional.map` or `Array.filter` remains `unknown` because imported overloads
can change which higher-order method runs. The implemented subset leaves construction alone, an uninvoked
method reference, uncertain bindings, conditional compilation, macros,
registration, and other unsupported forms `unknown`. Swift v12 establishes
positive source evidence only and assigns no Swift declaration `dead`.
Liveness provides syntactic runtime-use evidence without proving that a
function is reachable or an Optional contains a value.

The versioned acceptance corpus is under
[`tests/fixtures/liveness/v1`](../tests/fixtures/liveness/v1). Its
`cases.json` records the expected status and source files for Python, Swift,
and Rust examples of cross-file use, module aliases, import-based re-exports,
runtime class checks and patterns, static type registries, dynamic exports,
cyclic re-exports, unreferenced private declarations, exported/public
declarations, unresolved dynamic lookup, and explicit runtime registration.
The test suite exercises all three languages. Swift cross-file evaluation is
implemented. The corpus records `implemented_status` where the current
resolver differs from a fixture's target status.
The bounded real-package audits and their limits are recorded in
[`python-liveness-real-package-audit.md`](python-liveness-real-package-audit.md)
and [`rust-liveness-real-package-audit.md`](rust-liveness-real-package-audit.md).
