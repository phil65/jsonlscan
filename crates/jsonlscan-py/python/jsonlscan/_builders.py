"""Builders for queries: expressions, predicates and aggregates.

Each builder turns into the JSON spec the Rust core reads (see the README); plain dicts in
that format are accepted everywhere a builder is.
"""

from collections.abc import Iterable, Mapping, Sequence
from typing import Final, Literal, NoReturn

type JsonValue = bool | int | float | str | list[JsonValue] | dict[str, JsonValue] | None
type Scalar = bool | int | float | str | None
type ValueType = Literal["null", "boolean", "number", "string", "array", "object"]

type ExprLike = Expr | str | Sequence[str | int] | Mapping[str, JsonValue]
"""An expression: a builder, a field path (``"a.b[0]"`` or ``["a", "b", 0]``) or a spec dict."""
type PredicateLike = Predicate | Mapping[str, JsonValue]
type AggregateLike = Aggregate | Mapping[str, JsonValue]

_VALUE_TYPES: Final = frozenset({"null", "boolean", "number", "string", "array", "object"})


def expr_spec(expr: ExprLike) -> JsonValue:
    """The spec of an expression."""
    match expr:
        case Expr():
            return expr.to_spec()
        case str():
            return expr
        case Mapping():
            return dict(expr)
        case _:
            return list(expr)


def predicate_spec(predicate: PredicateLike) -> JsonValue:
    """The spec of a predicate."""
    if isinstance(predicate, Predicate):
        return predicate.to_spec()
    return dict(predicate)


def aggregate_spec(aggregate: AggregateLike) -> JsonValue:
    """The spec of an aggregate."""
    if isinstance(aggregate, Aggregate):
        return aggregate.to_spec()
    return dict(aggregate)


class Expr:
    """A value computed for each line: a field, the file, the line number, ..."""

    __slots__ = ("_spec",)

    def __init__(self, spec: JsonValue) -> None:
        self._spec = spec

    def to_spec(self) -> JsonValue:
        """The JSON spec."""
        return self._spec

    def __repr__(self) -> str:
        return f"Expr({self._spec!r})"

    def __bool__(self) -> NoReturn:
        """An expression isn't true or false: ``a and b`` would leave out ``a``."""
        msg = "an expression has no truth value: compare it (.eq(), .exists(), ...)"
        raise TypeError(msg)

    def slice(self, start: int = 0, end: int | None = None) -> Expr:
        """Characters ``start:end`` of a string (other values: missing)."""
        if start < 0 or (end is not None and end < 0):
            msg = "slice bounds must be non-negative"
            raise ValueError(msg)
        spec: dict[str, JsonValue] = {"kind": "slice", "expr": self._spec, "start": start}
        if end is not None:
            spec["end"] = end
        return Expr(spec)

    def _cmp(self, op: str, value: Scalar) -> Predicate:
        return Predicate({"op": op, "expr": self._spec, "value": value})

    def eq(self, value: Scalar) -> Predicate:
        """Equal (numbers by value: ``1 == 1.0``)."""
        return self._cmp("eq", value)

    def ne(self, value: Scalar) -> Predicate:
        """Not equal; false when the value is missing (use ``~expr.eq(v)`` to include those)."""
        return self._cmp("ne", value)

    def lt(self, value: Scalar) -> Predicate:
        """Less than."""
        return self._cmp("lt", value)

    def le(self, value: Scalar) -> Predicate:
        """Less than or equal."""
        return self._cmp("lte", value)

    def gt(self, value: Scalar) -> Predicate:
        """Greater than."""
        return self._cmp("gt", value)

    def ge(self, value: Scalar) -> Predicate:
        """Greater than or equal."""
        return self._cmp("gte", value)

    def is_in(self, values: Iterable[Scalar]) -> Predicate:
        """Equal to one of ``values``.

        Raises:
            TypeError: ``values`` is a string.
        """
        if isinstance(values, str):
            msg = f"is_in needs several values, not a string (use [{values!r}])"
            raise TypeError(msg)
        return Predicate({"op": "in", "expr": self._spec, "values": list(values)})

    def exists(self) -> Predicate:
        """The line has this value (``null`` counts)."""
        return Predicate({"op": "exists", "expr": self._spec})

    def is_type(self, value_type: ValueType) -> Predicate:
        """The value has this JSON type."""
        if value_type not in _VALUE_TYPES:
            msg = f"unknown JSON type {value_type!r}"
            raise ValueError(msg)
        return Predicate({"op": "is_type", "expr": self._spec, "type": value_type})

    def contains(self, text: str) -> Predicate:
        """A string containing ``text``."""
        return Predicate({"op": "contains", "expr": self._spec, "value": text})

    def starts_with(self, prefix: str) -> Predicate:
        """A string starting with ``prefix``."""
        return Predicate({"op": "starts_with", "expr": self._spec, "value": prefix})

    def ends_with(self, suffix: str) -> Predicate:
        """A string ending with ``suffix``."""
        return Predicate({"op": "ends_with", "expr": self._spec, "value": suffix})


def _combine(op: Literal["and", "or"], *specs: JsonValue) -> JsonValue:
    """The specs joined with ``op``, flat, so that long chains don't nest deeply."""
    args: list[JsonValue] = []
    for spec in specs:
        match spec:
            case {"op": inner, "args": list(items), **rest} if inner == op and not rest:
                args += items
            case _:
                args.append(spec)
    return {"op": op, "args": args}


class Predicate:
    """A condition on a line. Combine with ``&``, ``|`` and ``~``."""

    __slots__ = ("_spec",)

    def __init__(self, spec: JsonValue) -> None:
        self._spec = spec

    def to_spec(self) -> JsonValue:
        """The JSON spec."""
        return self._spec

    def __repr__(self) -> str:
        return f"Predicate({self._spec!r})"

    def __bool__(self) -> NoReturn:
        """A predicate isn't true or false: ``p and q`` would leave out ``p``."""
        msg = "a predicate has no truth value: use &, | and ~ instead of and, or and not"
        raise TypeError(msg)

    def __and__(self, other: PredicateLike) -> Predicate:
        return Predicate(_combine("and", self._spec, predicate_spec(other)))

    def __or__(self, other: PredicateLike) -> Predicate:
        return Predicate(_combine("or", self._spec, predicate_spec(other)))

    def __invert__(self) -> Predicate:
        return Predicate({"op": "not", "arg": self._spec})


class Aggregate:
    """How the values of a group combine into one."""

    __slots__ = ("_spec",)

    def __init__(self, spec: dict[str, JsonValue]) -> None:
        self._spec = spec

    def to_spec(self) -> JsonValue:
        """The JSON spec."""
        return self._spec

    def __repr__(self) -> str:
        return f"Aggregate({self._spec!r})"

    def where(self, predicate: PredicateLike) -> Aggregate:
        """Only lines of the group matching ``predicate``."""
        return Aggregate({**self._spec, "where": predicate_spec(predicate)})


def field(path: str | Sequence[str | int]) -> Expr:
    """The value at ``path``: ``"message.content[0].text"`` or ``["message", "content", 0]``."""
    return Expr(path if isinstance(path, str) else list(path))


def file() -> Expr:
    """The path of the file the line is in."""
    return Expr({"kind": "file"})


def line() -> Expr:
    """The line's number in its file, from 1 (blank lines count)."""
    return Expr({"kind": "line"})


def offset() -> Expr:
    """The byte offset of the line's start in its file."""
    return Expr({"kind": "offset"})


def raw() -> Expr:
    """The line's text."""
    return Expr({"kind": "raw"})


def line_contains(text: str) -> Predicate:
    """The line's text contains ``text`` (checked on the bytes, without parsing)."""
    return Predicate({"op": "line_contains", "value": text})


def all_of(*predicates: PredicateLike) -> Predicate:
    """All of them (true when empty)."""
    return Predicate({"op": "and", "args": [predicate_spec(p) for p in predicates]})


def any_of(*predicates: PredicateLike) -> Predicate:
    """Any of them (false when empty)."""
    return Predicate({"op": "or", "args": [predicate_spec(p) for p in predicates]})


def _agg(op: str, expr: ExprLike | None, where: PredicateLike | None) -> Aggregate:
    spec: dict[str, JsonValue] = {"op": op}
    if expr is not None:
        spec["expr"] = expr_spec(expr)
    if where is not None:
        spec["where"] = predicate_spec(where)
    return Aggregate(spec)


def count(expr: ExprLike | None = None, *, where: PredicateLike | None = None) -> Aggregate:
    """The number of lines; with ``expr``, of lines where it is present and not null."""
    return _agg("count", expr, where)


def sum(expr: ExprLike, *, where: PredicateLike | None = None) -> Aggregate:  # noqa: A001
    """The exact sum of the numbers (other values are skipped); 0 when there are none."""
    return _agg("sum", expr, where)


def min(expr: ExprLike, *, where: PredicateLike | None = None) -> Aggregate:  # noqa: A001
    """The smallest present, non-null value (booleans < numbers < strings < arrays/objects)."""
    return _agg("min", expr, where)


def max(expr: ExprLike, *, where: PredicateLike | None = None) -> Aggregate:  # noqa: A001
    """The largest present, non-null value (same order as ``min``)."""
    return _agg("max", expr, where)


def first(expr: ExprLike, *, where: PredicateLike | None = None) -> Aggregate:
    """The first present, non-null value in file order."""
    return _agg("first", expr, where)


def last(expr: ExprLike, *, where: PredicateLike | None = None) -> Aggregate:
    """The last present, non-null value in file order."""
    return _agg("last", expr, where)


def distinct(expr: ExprLike, *, where: PredicateLike | None = None) -> Aggregate:
    """The distinct present, non-null values, in the order they first appear."""
    return _agg("distinct", expr, where)
