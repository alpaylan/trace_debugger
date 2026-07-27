"""A thin Python collector for the trace debugger.

Emits the NDJSON wire format (docs/wire-format-v1.md) to the trace-collector
daemon over a Unix socket (or to stdout for piping). Spans use contextvars for
parent tracking; events/prints capture the caller's file:line for free.

    import tracedbg as t
    t.init(dest=os.environ.get("TRACE_COLLECTOR_SOCK"))

    @t.instrument
    def work(): t.event("INFO", "hello", n=1)
"""
import contextvars
import functools
import json
import os
import socket
import sys
import threading
import time

_current = contextvars.ContextVar("tracedbg_span", default=None)
_counter = 0
_counter_lock = threading.Lock()
_out = None
_out_lock = threading.Lock()
_source_root = os.getcwd()

# Python logging levels -> the schema's normalized set.
_LEVELMAP = {
    "CRITICAL": "ERROR", "FATAL": "ERROR", "ERROR": "ERROR",
    "WARNING": "WARN", "WARN": "WARN",
    "INFO": "INFO", "DEBUG": "DEBUG", "TRACE": "TRACE", "PRINT": "PRINT",
}


def _next_id():
    global _counter
    with _counter_lock:
        _counter += 1
        return _counter


def _relpath(path):
    try:
        return os.path.relpath(path, _source_root)
    except ValueError:
        return path


def _send(obj):
    if _out is None:
        return
    line = json.dumps(obj, separators=(",", ":")) + "\n"
    with _out_lock:
        try:
            _out.write(line)
            _out.flush()
        except Exception:
            pass


def _caller(depth=2):
    """(file, line) of the user code `depth` frames up."""
    f = sys._getframe(depth)
    return _relpath(f.f_code.co_filename), f.f_lineno


def init(dest=None, producer="python/0.1", source_root=None):
    """Connect the collector. `dest` is a Unix socket path; if it's missing or
    None, NDJSON is written to stdout (pipe it into `trace-collector`)."""
    global _out, _source_root
    if source_root:
        _source_root = source_root
    if dest and os.path.exists(dest):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(dest)
        _out = s.makefile("w")
    else:
        _out = sys.stdout
    _send({"t": "hello", "schema_version": 1,
           "producer": producer, "source_root": _source_root})


class span:
    """Context manager for a span. Location defaults to the `with` site."""
    def __init__(self, name, file=None, line=None, **fields):
        self.name = name
        self.file = file
        self.line = line
        self.fields = fields

    def __enter__(self):
        self.id = _next_id()
        self.parent = _current.get()
        file, line = (self.file, self.line)
        if file is None:
            file, line = _caller(2)
        _send({"t": "span_open", "span": self.id, "parent": self.parent,
               "name": self.name, "file": file, "line": line, "module": None,
               "fields": self.fields, "ts": time.time_ns()})
        self._token = _current.set(self.id)
        return self

    def __exit__(self, *exc):
        _send({"t": "span_close", "span": self.id, "ts": time.time_ns()})
        _current.reset(self._token)
        return False


def instrument(fn):
    """Decorator: wrap a function in a span named after it, located at its def."""
    file = _relpath(fn.__code__.co_filename)
    line = fn.__code__.co_firstlineno

    @functools.wraps(fn)
    def wrapper(*args, **kwargs):
        with span(fn.__name__, file=file, line=line):
            return fn(*args, **kwargs)
    return wrapper


def event(level, message, **fields):
    file, line = _caller(2)
    _send({"t": "event", "span": _current.get(),
           "level": _LEVELMAP.get(str(level).upper(), "INFO"), "message": message,
           "file": file, "line": line, "module": None,
           "fields": fields, "ts": time.time_ns()})


def tprint(*args, **fields):
    """Like print(), but also recorded as a breakpointable PRINT event."""
    msg = " ".join(str(a) for a in args)
    print(msg)
    file, line = _caller(2)
    _send({"t": "event", "span": _current.get(), "level": "PRINT",
           "message": msg, "file": file, "line": line, "module": None,
           "fields": fields, "ts": time.time_ns()})


class Handler:
    """A logging.Handler so existing `logging` calls flow in unchanged.

        logging.getLogger().addHandler(tracedbg.Handler())
    """
    def __init__(self):
        import logging
        self._base = logging.Handler()
        self.level = logging.NOTSET

    def handle(self, record):
        _send({"t": "event", "span": _current.get(),
               "level": _LEVELMAP.get(record.levelname, "INFO"),
               "message": record.getMessage(),
               "file": _relpath(record.pathname), "line": record.lineno,
               "module": record.module, "fields": {}, "ts": time.time_ns()})

    # minimal logging.Handler surface
    def setLevel(self, level):
        self.level = level

    def setFormatter(self, fmt):
        pass
