mod emitter;
mod loader;
mod tags;

use crate::emitter::YamlEmitter;
use pyo3::exceptions::{PyIOError, PyTypeError, PyValueError};
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{
    PyAnyMethods, PyBool, PyByteArray, PyBytes, PyDict, PyDictMethods, PyFloat, PyInt, PyIterator,
    PyList, PyModule, PySequence, PySequenceMethods, PyString, PyTuple,
};
use pyo3::Bound;
use pyo3::IntoPyObjectExt;
use saphyr::{Mapping, Scalar, Tag, Yaml};
use saphyr_parser::{Input, Parser, ScalarStyle};
use std::borrow::Cow;
use std::cell::{Cell, UnsafeCell};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

type Result<T> = PyResult<T>;

static ABC_TYPES: PyOnceLock<(Py<PyAny>, Py<PyAny>)> = PyOnceLock::new();
static BUILTINS_ID: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
static EXPANDUSER: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
const GIL_RELEASE_MIN_PARSE_LEN: usize = 2048;
const GIL_RELEASE_MIN_EMIT_DOCS: usize = 4;
const GIL_RELEASE_MIN_EMIT_COLLECTION_LEN: usize = 32;

fn unexpected_item_description(obj: &Bound<'_, PyAny>) -> String {
    let ty = obj
        .get_type()
        .name()
        .map(|name| name.to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    let mut repr = obj
        .repr()
        .and_then(|s| s.to_str().map(|text| text.to_string()))
        .unwrap_or_else(|_| "<repr failed>".to_string());
    const REPR_LIMIT: usize = 200;
    if repr.len() > REPR_LIMIT {
        let mut end = REPR_LIMIT;
        while !repr.is_char_boundary(end) {
            end -= 1;
        }
        repr.truncate(end);
        repr.push_str("...");
    }
    format!("{ty}: {repr}")
}

fn pathlike_to_pathbuf(obj: &Bound<'_, PyAny>) -> Result<Option<PathBuf>> {
    match obj.extract::<PathBuf>() {
        Ok(path) => Ok(Some(expand_user_path(obj, path)?)),
        Err(err) => {
            if err.is_instance_of::<PyTypeError>(obj.py()) {
                Ok(None)
            } else {
                Err(err)
            }
        }
    }
}

fn expand_user_path(obj: &Bound<'_, PyAny>, path: PathBuf) -> Result<PathBuf> {
    if path.as_os_str().as_encoded_bytes().first() != Some(&b'~') {
        return Ok(path);
    }

    let py = obj.py();
    let expanduser = EXPANDUSER.get_or_try_init(py, || -> Result<_> {
        Ok(PyModule::import(py, "os")?
            .getattr("path")?
            .getattr("expanduser")?
            .unbind())
    })?;
    expanduser.bind(py).call1((obj,))?.extract()
}

type HandlerRegistry = HashMap<Tag, Py<PyAny>>;

fn handler_registry_from_arg(
    py: Python<'_>,
    handlers: Option<&Py<PyAny>>,
) -> Result<HandlerRegistry> {
    let Some(obj) = handlers else {
        return Ok(HashMap::new());
    };
    let dict = obj.bind(py).cast::<PyDict>().map_err(|_| {
        PyTypeError::new_err("`handlers` must be a dict mapping tag strings to callables")
    })?;
    let mut registry = HashMap::with_capacity(dict.len());
    for (key, handler) in dict.iter() {
        let name = key.cast::<PyString>()?.to_str()?;
        if !handler.is_callable() {
            return Err(PyTypeError::new_err(format!(
                "handler `{name}` must be callable"
            )));
        }
        let resolved = tags::handler(name).map_err(PyValueError::new_err)?;
        if registry.insert(resolved, handler.unbind()).is_some() {
            return Err(PyValueError::new_err(format!("duplicate handler `{name}`")));
        }
    }
    Ok(registry)
}

fn builtins_id(py: Python<'_>) -> Result<&Py<PyAny>> {
    BUILTINS_ID.get_or_try_init(py, || -> Result<_> {
        Ok(PyModule::import(py, "builtins")?.getattr("id")?.unbind())
    })
}

fn freeze_for_yaml_hash(py: Python<'_>, obj: &Bound<'_, PyAny>) -> Result<Py<PyAny>> {
    if let Ok(node) = obj.extract::<PyRef<YamlNode>>() {
        let tag_obj: Py<PyAny> = match &node.tag {
            Some(tag) => tag.clone_ref(py).into_any(),
            None => py.None(),
        };
        let frozen_value = freeze_for_yaml_hash(py, node.value.bind(py))?;
        let frozen = PyTuple::new(
            py,
            [
                PyString::new(py, "yaml").unbind().into_any(),
                tag_obj,
                frozen_value,
            ],
        )?;
        return Ok(frozen.unbind().into_any());
    }

    let (mapping_cls, sequence_cls) = abc_types(py)?;
    if obj.is_instance(mapping_cls.bind(py))? {
        let items = obj.getattr("items")?.call0()?;
        let iter = PyIterator::from_object(items.as_any())?;
        let mut frozen_pairs: Vec<Py<PyAny>> = Vec::new();
        for pair in iter {
            let pair = pair?;
            let tuple: Bound<'_, PyTuple> = pair
                .cast_into()
                .map_err(|_| PyTypeError::new_err("mapping items must be (key, value) pairs"))?;
            if tuple.len() != 2 {
                return Err(PyTypeError::new_err(
                    "mapping items must be (key, value) pairs",
                ));
            }
            let frozen_key = freeze_for_yaml_hash(py, &tuple.get_item(0)?)?;
            let frozen_value = freeze_for_yaml_hash(py, &tuple.get_item(1)?)?;
            let frozen_pair = PyTuple::new(py, [frozen_key, frozen_value])?;
            frozen_pairs.push(frozen_pair.unbind().into_any());
        }
        let frozen_pairs = PyTuple::new(py, frozen_pairs)?;
        let frozen = PyTuple::new(
            py,
            [
                PyString::new(py, "map").unbind().into_any(),
                frozen_pairs.unbind().into_any(),
            ],
        )?;
        return Ok(frozen.unbind().into_any());
    }

    if obj.is_instance(sequence_cls.bind(py))?
        && !obj.is_instance_of::<PyString>()
        && !obj.is_instance_of::<PyBytes>()
        && !obj.is_instance_of::<PyByteArray>()
    {
        let iter = PyIterator::from_object(obj.as_any())?;
        let mut frozen_items: Vec<Py<PyAny>> = Vec::new();
        for item in iter {
            frozen_items.push(freeze_for_yaml_hash(py, &item?)?);
        }
        let frozen_items = PyTuple::new(py, frozen_items)?;
        let frozen = PyTuple::new(
            py,
            [
                PyString::new(py, "seq").unbind().into_any(),
                frozen_items.unbind().into_any(),
            ],
        )?;
        return Ok(frozen.unbind().into_any());
    }

    match obj.hash() {
        Ok(_) => Ok(obj.clone().unbind()),
        Err(err) if err.is_instance_of::<PyTypeError>(py) => {
            let id_func = builtins_id(py)?;
            let id_obj = id_func.bind(py).call1((obj,))?.unbind();
            let frozen = PyTuple::new(
                py,
                [PyString::new(py, "unhashable").unbind().into_any(), id_obj],
            )?;
            Ok(frozen.unbind().into_any())
        }
        Err(err) => Err(err),
    }
}

/// A wrapper for unhashable mapping keys and tagged YAML nodes.
///
/// `Yaml` serves two purposes:
///
/// - Represent a `list` or `dict` as a mapping key. `parse_yaml()` and `read_yaml()`
///   wrap keys that Python cannot hash; you can also wrap a `list` or `dict` yourself.
/// - Represent a tagged YAML node. Pass a value and tag to `Yaml` when writing
///   with `format_yaml()` or `write_yaml()`. When reading, `parse_yaml()` and
///   `read_yaml()` use `Yaml` to preserve tags outside the YAML 1.2 core schema
///   when no matching handler is supplied.
///
/// Indexing, iteration, and `len()` operate on the wrapped `list` or `dict`. `Yaml`
/// objects are hashable, and their `value` and `tag` attributes are read-only.
/// For `list` and `dict` values, hashing and equality use the tag and the contents
/// at construction, including `dict` item order.
///
/// Args:
///     value (object): The wrapped value.
///     tag (str | None): The YAML tag, or `None` for an untagged value. Simple
///         names such as `"gizmo"` become local tags (`"!gizmo"`). A verbatim
///         tag such as `"!<gizmo>"` remains distinct.
///
/// Examples:
///     >>> Yaml("1 + x", "!expr")
///     Yaml(value='1 + x', tag='!expr')
///     >>> parse_yaml("? [a, b]\n: 1")
///     {Yaml(['a', 'b']): 1}
#[pyclass(name = "Yaml", module = "yaml12")]
struct YamlNode {
    value: Py<PyAny>,
    tag: Option<Py<PyString>>,
    frozen: Py<PyAny>,
    hash: isize,
}

impl YamlNode {
    fn new_internal(py: Python<'_>, value: Py<PyAny>, tag: Option<Py<PyString>>) -> Result<Self> {
        let tag = match tag {
            None => None,
            Some(tag_obj) => {
                let text = tag_obj.bind(py).to_str()?;
                let normalized = tags::normalize(text);
                if normalized.as_ref() == text {
                    Some(tag_obj)
                } else {
                    Some(PyString::new(py, normalized.as_ref()).unbind())
                }
            }
        };

        let tag_obj: Py<PyAny> = match &tag {
            Some(tag) => tag.clone_ref(py).into_any(),
            None => py.None(),
        };
        let frozen_value = freeze_for_yaml_hash(py, value.bind(py))?;
        let frozen = PyTuple::new(
            py,
            [
                PyString::new(py, "tagged").unbind().into_any(),
                tag_obj,
                frozen_value,
            ],
        )?;
        let frozen_any = frozen.unbind().into_any();
        let hash = frozen_any.bind(py).hash()?;

        Ok(Self {
            value,
            tag,
            frozen: frozen_any,
            hash,
        })
    }

    fn proxy_target(&self, py: Python<'_>) -> Result<Option<Py<PyAny>>> {
        let mut target = self.value.clone_ref(py);
        if let Ok(inner) = target.bind(py).extract::<PyRef<YamlNode>>() {
            target = inner.value.clone_ref(py);
        }

        let bound = target.bind(py);
        if bound.is_instance_of::<PyString>()
            || bound.is_instance_of::<PyBytes>()
            || bound.is_instance_of::<PyByteArray>()
        {
            return Ok(None);
        }

        let (mapping_cls, sequence_cls) = abc_types(py)?;
        if bound.is_instance(mapping_cls.bind(py))? || bound.is_instance(sequence_cls.bind(py))? {
            return Ok(Some(target));
        }

        Ok(None)
    }
}

#[pymethods]
impl YamlNode {
    #[new]
    #[pyo3(signature = (value, tag=None))]
    fn new(py: Python<'_>, value: Py<PyAny>, tag: Option<Py<PyString>>) -> Result<Self> {
        Self::new_internal(py, value, tag)
    }

    /// The wrapped value.
    #[getter]
    fn value(&self, py: Python<'_>) -> Py<PyAny> {
        self.value.clone_ref(py)
    }

    /// The YAML tag in normalized form, or `None` for an untagged value.
    #[getter]
    fn tag(&self, py: Python<'_>) -> Option<Py<PyString>> {
        self.tag.as_ref().map(|tag| tag.clone_ref(py))
    }

    fn __hash__(&self) -> isize {
        self.hash
    }

    fn __repr__(&self, py: Python<'_>) -> Result<String> {
        let value = self
            .value
            .bind(py)
            .repr()
            .and_then(|repr| repr.to_str().map(|text| text.to_owned()))
            .unwrap_or_else(|_| "<repr failed>".to_string());

        if let Some(tag) = &self.tag {
            let tag_repr = tag
                .bind(py)
                .repr()
                .and_then(|repr| repr.to_str().map(|text| text.to_owned()))
                .unwrap_or_else(|_| "<repr failed>".to_string());
            Ok(format!("Yaml(value={value}, tag={tag_repr})"))
        } else {
            Ok(format!("Yaml({value})"))
        }
    }

    fn __reduce__(&self, py: Python<'_>) -> Result<Py<PyAny>> {
        let cls = py.get_type::<YamlNode>().unbind().into_any();
        let tag_obj: Py<PyAny> = match &self.tag {
            Some(tag) => tag.clone_ref(py).into_any(),
            None => py.None(),
        };
        let args = PyTuple::new(py, [self.value.clone_ref(py), tag_obj])?;
        let reduced = PyTuple::new(py, [cls, args.unbind().into_any()])?;
        Ok(reduced.unbind().into_any())
    }

    fn __getitem__(&self, py: Python<'_>, key: Py<PyAny>) -> Result<Py<PyAny>> {
        let Some(target) = self.proxy_target(py)? else {
            return Err(PyTypeError::new_err("Yaml.value does not support indexing"));
        };

        Ok(target.bind(py).get_item(key.bind(py))?.unbind())
    }

    fn __iter__(&self, py: Python<'_>) -> Result<Py<PyAny>> {
        let Some(target) = self.proxy_target(py)? else {
            return Err(PyTypeError::new_err("Yaml.value is not iterable"));
        };

        Ok(PyIterator::from_object(target.bind(py).as_any())?
            .unbind()
            .into_any())
    }

    fn __len__(&self, py: Python<'_>) -> Result<usize> {
        let Some(target) = self.proxy_target(py)? else {
            return Err(PyTypeError::new_err("Yaml.value has no len()"));
        };

        target.bind(py).len()
    }

    fn __richcmp__(
        &self,
        py: Python<'_>,
        other: &Bound<'_, PyAny>,
        op: pyo3::basic::CompareOp,
    ) -> Result<Py<PyAny>> {
        let Ok(other_node) = other.extract::<PyRef<YamlNode>>() else {
            return Ok(py.NotImplemented());
        };

        let is_equal = self.frozen.bind(py).eq(other_node.frozen.bind(py))?;

        match op {
            pyo3::basic::CompareOp::Eq => Ok(is_equal.into_py_any(py)?),
            pyo3::basic::CompareOp::Ne => Ok((!is_equal).into_py_any(py)?),
            _ => Ok(py.NotImplemented()),
        }
    }
}

#[pyfunction(signature = (text, multi=false, handlers=None))]
/// Parse YAML text into Python values.
///
/// Args:
///     text (str | Iterable[str]): YAML text, or an iterable yielding text chunks.
///         Chunks are concatenated exactly as provided (no implicit separators are inserted).
///     multi (bool): Return a list of documents when true; otherwise a single document or None for empty input.
///     handlers (dict[str, Callable] | None): Handlers for values and keys.
///         Scalar handlers receive decoded text. Use `!!int`, `!!float`, `!!bool`,
///         `!!null`, or `!!str` to handle implicit and explicit scalar tags.
///         Handlers for tagged collections receive a list or dict.
///
/// Returns:
///     object: Parsed value(s): YAML mappings become `dict`, sequences become `list`, and scalars
///         resolve using the YAML 1.2 core schema to `bool`/`int`/`float`/`None`/`str`. Unhashable
///         mapping keys (for example `list`/`dict`) are wrapped in the lightweight `Yaml` wrapper
///         to keep them hashable. Tagged nodes without a matching handler are also wrapped in `Yaml`
///         so the tag can be preserved.
///
/// Raises:
///     ValueError: On invalid YAML, duplicate mapping keys, or keys that
///         compare equal after conversion to Python.
///     TypeError: When inputs are the wrong type or handlers are not callables.
///     Exception: Propagated directly from user-provided handlers.
///
/// Examples:
///     >>> parse_yaml('foo: 1\nbar: true')
///     {'foo': 1, 'bar': True}
fn parse_yaml(
    py: Python<'_>,
    text: Py<PyAny>,
    multi: bool,
    handlers: Option<Py<PyAny>>,
) -> Result<Py<PyAny>> {
    let handlers = &handler_registry_from_arg(py, handlers.as_ref())?;

    let bound = text.bind(py);
    if let Ok(s) = bound.cast::<PyString>() {
        let src = s.to_str()?;
        if src.is_empty() {
            return if multi {
                Ok(PyList::empty(py).unbind().into())
            } else {
                Ok(py.None())
            };
        }
        let docs = load_yaml_documents(py, src, multi, handlers)?;
        return docs_to_python(py, docs, multi, handlers);
    }

    if let Ok(seq) = bound.cast::<PySequence>() {
        let len = seq.len()?;
        if len == 0 {
            return if multi {
                Ok(PyList::empty(py).unbind().into())
            } else {
                Ok(py.None())
            };
        }
        let mut lines: Vec<Py<PyString>> = Vec::with_capacity(len);
        for idx in 0..len {
            let item = seq.get_item(idx)?;
            let s: Bound<'_, PyString> = item.cast_into().map_err(|err| {
                let item = err.into_inner();
                PyTypeError::new_err(format!(
                    "`text` sequence must contain only strings (index {idx} got {})",
                    unexpected_item_description(&item)
                ))
            })?;
            lines.push(s.unbind());
        }

        let mut slices: Vec<&str> = Vec::with_capacity(lines.len());
        let mut total_bytes: usize = 0;
        for line in &lines {
            let slice = line.bind(py).to_str()?;
            total_bytes = total_bytes.saturating_add(slice.len());
            slices.push(slice);
        }
        let release_gil = should_release_gil_for_parse(total_bytes);
        let docs = load_yaml_documents_slices(py, &slices, multi, release_gil, handlers)?;
        return docs_to_python(py, docs, multi, handlers);
    }

    let (mapping_cls, _) = abc_types(py)?;
    if bound.is_instance(mapping_cls.bind(py))? {
        return Err(PyTypeError::new_err(
            "`text` must be a string or an iterable of strings",
        ));
    }

    if let Ok(iter) = PyIterator::from_object(bound.as_any()) {
        let mut lines: Vec<Py<PyString>> = Vec::new();
        for (idx, item) in iter.enumerate() {
            let item = item?;
            let s: Bound<'_, PyString> = item.cast_into().map_err(|err| {
                let item = err.into_inner();
                PyTypeError::new_err(format!(
                    "`text` iterable must yield only strings (index {idx} got {})",
                    unexpected_item_description(&item)
                ))
            })?;
            lines.push(s.unbind());
        }
        if lines.is_empty() {
            return if multi {
                Ok(PyList::empty(py).unbind().into())
            } else {
                Ok(py.None())
            };
        }

        let mut slices: Vec<&str> = Vec::with_capacity(lines.len());
        let mut total_bytes: usize = 0;
        for line in &lines {
            let slice = line.bind(py).to_str()?;
            total_bytes = total_bytes.saturating_add(slice.len());
            slices.push(slice);
        }
        let release_gil = should_release_gil_for_parse(total_bytes);
        let docs = load_yaml_documents_slices(py, &slices, multi, release_gil, handlers)?;
        return docs_to_python(py, docs, multi, handlers);
    }

    Err(PyTypeError::new_err(
        "`text` must be a string or an iterable of strings",
    ))
}

#[pyfunction(signature = (path, multi=false, handlers=None))]
/// Read a YAML file from `path` and parse it.
///
/// Args:
///     path (str | os.PathLike | object with .read): Filesystem path or readable object whose `.read()` returns str/bytes. Filesystem paths beginning with `~` are expanded using `os.path.expanduser()`.
///     multi (bool): Return a list of documents when true; otherwise a single document or None for empty input.
///     handlers (dict[str, Callable] | None): Handlers for values and keys.
///         Scalar handlers receive decoded text. Use `!!int`, `!!float`, `!!bool`,
///         `!!null`, or `!!str` to handle implicit and explicit scalar tags.
///         Handlers for tagged collections receive a list or dict.
///
/// Returns:
///     object: Parsed value(s): YAML mappings become `dict`, sequences become `list`, and scalars
///         resolve using the YAML 1.2 core schema to `bool`/`int`/`float`/`None`/`str`. Unhashable
///         mapping keys (for example `list`/`dict`) are wrapped in the lightweight `Yaml` wrapper
///         to keep them hashable. Tagged nodes without a matching handler are also wrapped in `Yaml`
///         so the tag can be preserved.
///
/// Raises:
///     IOError: When the file cannot be read.
///     ValueError: On invalid YAML, duplicate mapping keys, or keys that
///         compare equal after conversion to Python.
///     TypeError: When handlers are not callables or inputs are the wrong type.
///     Exception: Propagated directly from user-provided handlers.
///
/// Examples:
///     >>> read_yaml('config.yml')
///     {'debug': True}
fn read_yaml(
    py: Python<'_>,
    path: Py<PyAny>,
    multi: bool,
    handlers: Option<Py<PyAny>>,
) -> Result<Py<PyAny>> {
    let handlers = &handler_registry_from_arg(py, handlers.as_ref())?;

    let bound = path.bind(py);
    if let Ok(s) = bound.cast::<PyString>() {
        let path_str = s.to_str()?;
        if path_str.as_bytes().first() == Some(&b'~') {
            let path_buf = expand_user_path(bound, PathBuf::from(path_str))?;
            let contents = py.detach(|| fs::read_to_string(&path_buf)).map_err(|err| {
                PyIOError::new_err(format!("failed to read `{}`: {err}", path_buf.display()))
            })?;
            let docs = load_yaml_documents(py, &contents, multi, handlers)?;
            return docs_to_python(py, docs, multi, handlers);
        }
        let contents = py
            .detach(|| fs::read_to_string(path_str))
            .map_err(|err| PyIOError::new_err(format!("failed to read `{path_str}`: {err}")))?;
        let docs = load_yaml_documents(py, &contents, multi, handlers)?;
        return docs_to_python(py, docs, multi, handlers);
    }

    if let Some(path_buf) = pathlike_to_pathbuf(bound)? {
        let contents = py.detach(|| fs::read_to_string(&path_buf)).map_err(|err| {
            PyIOError::new_err(format!("failed to read `{}`: {err}", path_buf.display()))
        })?;
        let docs = load_yaml_documents(py, &contents, multi, handlers)?;
        return docs_to_python(py, docs, multi, handlers);
    }

    if let Ok(read) = bound.getattr("read") {
        let reader = read.unbind();
        let reader_bound = reader.bind(py);
        let read_result = reader_bound.call0().or_else(|err| {
            if err.is_instance_of::<PyTypeError>(py) {
                reader_bound.call1((-1isize,))
            } else {
                Err(err)
            }
        })?;

        if let Ok(s) = read_result.cast::<PyString>() {
            let text = s.to_str()?;
            let docs = load_yaml_documents(py, text, multi, handlers)?;
            return docs_to_python(py, docs, multi, handlers);
        }

        if let Ok(bytes) = read_result.cast::<PyBytes>() {
            let text = std::str::from_utf8(bytes.as_bytes()).map_err(|err| {
                PyValueError::new_err(format!("reader.read() returned non-UTF-8 bytes ({err})"))
            })?;
            let docs = load_yaml_documents(py, text, multi, handlers)?;
            return docs_to_python(py, docs, multi, handlers);
        }

        return Err(PyTypeError::new_err(
            "`read` must return str or bytes objects",
        ));
    }

    Err(PyTypeError::new_err(
        "`path` must be a string, a path-like object, or an object with .read()",
    ))
}

enum WidthArg {
    Integer(i64),
    Float(f64),
}

impl FromPyObject<'_, '_> for WidthArg {
    type Error = PyErr;

    fn extract(obj: Borrowed<'_, '_, PyAny>) -> PyResult<Self> {
        if obj.is_instance_of::<PyFloat>() {
            Ok(Self::Float(obj.extract()?))
        } else {
            Ok(Self::Integer(obj.extract()?))
        }
    }
}

fn width_arg(width: Option<WidthArg>) -> Result<Option<usize>> {
    match width {
        None => Ok(None),
        Some(WidthArg::Integer(width)) if width >= 1 => {
            Ok(Some(usize::try_from(width).unwrap_or(usize::MAX)))
        }
        Some(WidthArg::Float(width)) if !width.is_finite() => Ok(None),
        Some(WidthArg::Float(width)) if width >= 1.0 => Ok(Some(width.floor() as usize)),
        _ => Err(PyValueError::new_err("`width` must be >= 1, or None")),
    }
}

fn write_yaml_file(path: &Path, output: &str, append: bool) -> io::Result<()> {
    if append {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?
            .write_all(output.as_bytes())
    } else {
        fs::write(path, output)
    }
}

#[pyfunction(
    signature = (value, multi=false, width=Some(WidthArg::Integer(80))),
    text_signature = "(value, multi=False, width=80)"
)]
/// Serialize a Python value to a YAML string.
///
/// Args:
///     value (object): Python value or Yaml to serialize; for `multi` the value must be a sequence of documents.
///     multi (bool): Emit a multi-document stream when true; otherwise a single document.
///     width (int | None): Target maximum line width. None disables wrapping.
///
/// Returns:
///     str: YAML text; each document in a multi-document stream begins with `---`.
///
/// Raises:
///     TypeError: When argument types are unsupported, or `multi` is true and value is not a sequence.
///     ValueError: For duplicate YAML keys, invalid tags or tagged values,
///         or a `width` less than one.
///
/// Examples:
///     >>> format_yaml({'foo': 1})
///     'foo: 1'
///     >>> format_yaml(['first', 'second'], multi=True).endswith('second\n')
///     True
fn format_yaml(
    py: Python<'_>,
    value: Py<PyAny>,
    multi: bool,
    width: Option<WidthArg>,
) -> Result<Py<PyAny>> {
    let width = width_arg(width)?;
    let bound = value.bind(py);
    let arena = PyStringArena::new();
    let yaml = py_to_yaml(py, bound, &arena, None)?;
    let output = format_yaml_impl(py, &yaml, multi, width)?;
    if multi {
        return Ok(PyString::new(py, output.as_str()).unbind().into_any());
    }
    let body = output.strip_prefix("---\n").unwrap_or(output.as_str());
    Ok(PyString::new(py, body).unbind().into_any())
}

#[pyfunction(
    signature = (value, path=None, multi=false, append=false, width=Some(WidthArg::Integer(80))),
    text_signature = "(value, path=None, multi=False, append=False, width=80)"
)]
/// Write a Python value to YAML at `path` or stdout.
///
/// Args:
///     value (object): Python value or Yaml to serialize; for `multi` the value must be a sequence of documents.
///     path (str | os.PathLike | text file-like | None): Destination path or object with `.write(str)`; when None the YAML is written to stdout. Filesystem paths beginning with `~` are expanded using `os.path.expanduser()`.
///     multi (bool): Emit a multi-document stream when true; otherwise a single document.
///     append (bool): Append complete YAML documents to a filesystem path instead of replacing it.
///     width (int | None): Target maximum line width. None disables wrapping.
///
/// Returns:
///     None
///
/// Raises:
///     IOError: When writing to the file or stdout fails.
///     TypeError: When argument types are unsupported, or `multi` is true and value is not a sequence.
///     ValueError: For duplicate YAML keys, invalid tags or tagged values,
///         or a `width` less than one.
///
/// Examples:
///     >>> write_yaml({'foo': 1}, path='out.yml')
///     >>> Path('out.yml').exists()
///     True
///     >>> write_yaml(['first', 'second'], multi=True)  # prints two documents beginning with '---'
fn write_yaml(
    py: Python<'_>,
    value: Py<PyAny>,
    path: Option<Py<PyAny>>,
    multi: bool,
    append: bool,
    width: Option<WidthArg>,
) -> Result<()> {
    let width = width_arg(width)?;
    let bound = value.bind(py);
    let arena = PyStringArena::new();
    let yaml = py_to_yaml(py, bound, &arena, None)?;
    let mut output = format_yaml_impl(py, &yaml, multi, width)?;
    if !multi {
        output.push('\n');
    }
    let Some(path_obj) = path else {
        write_to_stdout(py, &output)?;
        return Ok(());
    };

    let bound_path = path_obj.bind(py);
    if let Ok(path_str) = bound_path.cast::<PyString>() {
        let p = path_str.to_str()?;
        if p.as_bytes().first() == Some(&b'~') {
            let path_buf = expand_user_path(bound_path, PathBuf::from(p))?;
            py.detach(|| write_yaml_file(&path_buf, &output, append))
                .map_err(|err| {
                    PyIOError::new_err(format!("failed to write `{}`: {err}", path_buf.display()))
                })?;
            return Ok(());
        }
        py.detach(|| write_yaml_file(Path::new(p), &output, append))
            .map_err(|err| PyIOError::new_err(format!("failed to write `{p}`: {err}")))?;
        return Ok(());
    }

    if let Some(path_buf) = pathlike_to_pathbuf(bound_path)? {
        py.detach(|| write_yaml_file(&path_buf, &output, append))
            .map_err(|err| {
                PyIOError::new_err(format!("failed to write `{}`: {err}", path_buf.display()))
            })?;
        return Ok(());
    }

    if let Ok(write) = bound_path.getattr("write") {
        let writer = write.unbind();
        match write_all_text(py, &writer, output.as_str()) {
            Ok(()) => {}
            Err(WriteError::Call(err)) if err.is_instance_of::<PyTypeError>(py) => {
                let original = err.to_string();
                let augmented = PyTypeError::new_err(format!(
                    "writer must accept str; open the file in text mode (e.g. `open(path, 'w', encoding='utf-8')`) \
or wrap a binary stream with `io.TextIOWrapper(...)`. (writer.write(str) raised TypeError: {original})"
                ));
                augmented.set_cause(py, Some(err));
                return Err(augmented);
            }
            Err(err) => return Err(err.into_pyerr()),
        }
        return Ok(());
    }

    Err(PyTypeError::new_err(
        "`path` must be None, a string or path-like path, or an object with .write()",
    ))
}

#[pyfunction]
/// Debug helper: pretty-print parsed YAML nodes without converting to Python values.
fn _dbg_yaml(py: Python<'_>, text: Py<PyAny>) -> Result<()> {
    let handlers = &HandlerRegistry::new();
    let bound = text.bind(py);
    if let Ok(s) = bound.cast::<PyString>() {
        let src = s.to_str()?;
        if src.is_empty() {
            return Ok(());
        }
        let docs = load_yaml_documents(py, src, true, handlers)?;
        println!("{docs:#?}");
        return Ok(());
    }

    if let Ok(seq) = bound.cast::<PySequence>() {
        let len = seq.len()?;
        if len == 0 {
            return Ok(());
        }
        let mut lines: Vec<Py<PyString>> = Vec::with_capacity(len);
        for idx in 0..len {
            let item = seq.get_item(idx)?;
            let s: Bound<'_, PyString> = item.cast_into().map_err(|err| {
                let item = err.into_inner();
                PyTypeError::new_err(format!(
                    "`text` sequence must contain only strings (index {idx} got {})",
                    unexpected_item_description(&item)
                ))
            })?;
            lines.push(s.unbind());
        }
        let mut slices: Vec<&str> = Vec::with_capacity(lines.len());
        let mut total_bytes: usize = 0;
        for line in &lines {
            let slice = line.bind(py).to_str()?;
            total_bytes = total_bytes.saturating_add(slice.len());
            slices.push(slice);
        }
        let release_gil = should_release_gil_for_parse(total_bytes);
        let docs = load_yaml_documents_slices(py, &slices, true, release_gil, handlers)?;
        println!("{docs:#?}");
        return Ok(());
    }

    if let Ok(read) = bound.getattr("read") {
        let reader = read.unbind();
        let reader_bound = reader.bind(py);
        let read_result = reader_bound.call0().or_else(|err| {
            if err.is_instance_of::<PyTypeError>(py) {
                reader_bound.call1((-1isize,))
            } else {
                Err(err)
            }
        })?;

        if let Ok(s) = read_result.cast::<PyString>() {
            let text = s.to_str()?;
            let docs = load_yaml_documents(py, text, true, handlers)?;
            println!("{docs:#?}");
            return Ok(());
        }

        if let Ok(bytes) = read_result.cast::<PyBytes>() {
            let text = std::str::from_utf8(bytes.as_bytes()).map_err(|err| {
                PyValueError::new_err(format!("reader.read() returned non-UTF-8 bytes ({err})"))
            })?;
            let docs = load_yaml_documents(py, text, true, handlers)?;
            println!("{docs:#?}");
            return Ok(());
        }

        return Err(PyTypeError::new_err(
            "`read` must return str or bytes objects",
        ));
    }

    Err(PyTypeError::new_err(
        "`text` must be a string, a sequence of strings, or an object with .read()",
    ))
}

fn docs_to_python(
    py: Python<'_>,
    mut docs: Vec<Yaml<'_>>,
    multi: bool,
    handlers: &HandlerRegistry,
) -> Result<Py<PyAny>> {
    if multi {
        let mut values = Vec::with_capacity(docs.len());
        for doc in docs.iter_mut() {
            values.push(yaml_to_py(py, doc, false, handlers)?);
        }
        Ok(PyList::new(py, values)?.unbind().into_any())
    } else {
        match docs.first_mut() {
            Some(doc) => yaml_to_py(py, doc, false, handlers),
            None => Ok(py.None()),
        }
    }
}

fn should_release_gil_for_parse(text_len: usize) -> bool {
    text_len >= GIL_RELEASE_MIN_PARSE_LEN
}

fn should_release_gil_for_emit(value: &Yaml<'_>, multi: bool) -> bool {
    if multi {
        matches!(
            value,
            Yaml::Sequence(seq) if seq.len() >= GIL_RELEASE_MIN_EMIT_DOCS
        )
    } else {
        match value {
            Yaml::Sequence(seq) => seq.len() >= GIL_RELEASE_MIN_EMIT_COLLECTION_LEN,
            Yaml::Mapping(map) => map.len() >= GIL_RELEASE_MIN_EMIT_COLLECTION_LEN,
            _ => false,
        }
    }
}

fn load_yaml_documents<'a>(
    py: Python<'_>,
    text: &'a str,
    multi: bool,
    handlers: &'a HandlerRegistry,
) -> Result<Vec<Yaml<'a>>> {
    load_parser(
        py,
        Parser::new_from_str(text),
        multi,
        should_release_gil_for_parse(text.len()),
        handlers,
    )
}

fn load_yaml_documents_slices<'a>(
    py: Python<'_>,
    slices: &'a [&'a str],
    multi: bool,
    release_gil: bool,
    handlers: &'a HandlerRegistry,
) -> Result<Vec<Yaml<'a>>> {
    let parser = Parser::new_from_iter(slices.iter().flat_map(|s| s.chars()));
    load_parser(py, parser, multi, release_gil, handlers)
}

fn load_parser<'a>(
    py: Python<'_>,
    parser: Parser<'a, impl Input + Send>,
    multi: bool,
    release_gil: bool,
    handlers: &'a HandlerRegistry,
) -> Result<Vec<Yaml<'a>>> {
    let tags = handlers.keys();
    let load = move || loader::load(parser, multi, tags);
    let result = if release_gil { py.detach(load) } else { load() };
    result.map_err(|err| PyValueError::new_err(format!("YAML parse error: {err}")))
}

fn yaml_to_py(
    py: Python<'_>,
    node: &mut Yaml,
    is_key: bool,
    handlers: &HandlerRegistry,
) -> Result<Py<PyAny>> {
    match node {
        Yaml::Value(scalar) => Ok(scalar_to_py(py, scalar)),
        Yaml::Sequence(seq) => {
            let value = sequence_to_py(py, seq, handlers)?;
            if is_key {
                make_yaml_node(py, value, None)
            } else {
                Ok(value)
            }
        }
        Yaml::Mapping(map) => {
            let value = mapping_to_py(py, map, handlers)?;
            if is_key {
                make_yaml_node(py, value, None)
            } else {
                Ok(value)
            }
        }
        Yaml::Tagged(tag, inner) => convert_tagged(py, tag, inner.as_mut(), is_key, handlers),
        Yaml::Representation(text, _, Some(tag)) => {
            let handled = handlers[tag.as_ref()].call1(py, (text.as_ref(),))?;
            handler_result(py, handled, is_key)
        }
        Yaml::BadValue => Err(PyValueError::new_err("unresolved YAML alias")),
        Yaml::Alias(_) | Yaml::Representation(_, _, None) => {
            unreachable!("only handled scalars keep their representation")
        }
    }
}

fn scalar_to_py(py: Python<'_>, scalar: &Scalar) -> Py<PyAny> {
    match scalar {
        Scalar::Null => py.None(),
        Scalar::Boolean(v) => (*v)
            .into_py_any(py)
            .expect("bool conversion to Python should not fail"),
        Scalar::Integer(v) => (*v)
            .into_py_any(py)
            .expect("int conversion to Python should not fail"),
        Scalar::FloatingPoint(v) => v
            .into_inner()
            .into_py_any(py)
            .expect("float conversion to Python should not fail"),
        Scalar::String(v) => v
            .as_ref()
            .into_py_any(py)
            .expect("string conversion to Python should not fail"),
    }
}

fn sequence_to_py(
    py: Python<'_>,
    seq: &mut [Yaml],
    handlers: &HandlerRegistry,
) -> Result<Py<PyAny>> {
    let mut values = Vec::with_capacity(seq.len());
    for node in seq {
        values.push(yaml_to_py(py, node, false, handlers)?);
    }
    Ok(PyList::new(py, values)?.unbind().into_any())
}

fn mapping_to_py(
    py: Python<'_>,
    map: &mut Mapping,
    handlers: &HandlerRegistry,
) -> Result<Py<PyAny>> {
    let dict = PyDict::new(py);
    for (i, (mut key, mut value)) in map.drain().enumerate() {
        let key_obj = yaml_to_py(py, &mut key, true, handlers)?;
        let value_obj = yaml_to_py(py, &mut value, false, handlers)?;
        dict.set_item(key_obj, value_obj)?;
        // Distinct YAML keys can compare equal in Python, e.g. true and 1.
        // Check the size so user-defined keys are only hashed once.
        if dict.len() != i + 1 {
            return Err(PyValueError::new_err(
                "duplicate mapping key after conversion to Python",
            ));
        }
    }
    Ok(dict.unbind().into_any())
}

fn handler_result_needs_wrap(obj: &Bound<'_, PyAny>) -> Result<bool> {
    if obj.is_instance_of::<YamlNode>() || obj.is_none() {
        return Ok(false);
    }

    if obj.is_instance_of::<PyDict>() || obj.is_instance_of::<PyList>() {
        return Ok(true);
    }

    if obj.is_instance_of::<PyString>()
        || obj.is_instance_of::<PyBytes>()
        || obj.is_instance_of::<PyByteArray>()
    {
        return Ok(false);
    }

    Ok(obj
        .getattr_opt(pyo3::intern!(obj.py(), "__hash__"))?
        .is_some_and(|hash| hash.is_none()))
}

fn convert_tagged(
    py: Python<'_>,
    tag: &Tag,
    node: &mut Yaml,
    is_key: bool,
    handlers: &HandlerRegistry,
) -> Result<Py<PyAny>> {
    let value = yaml_to_py(py, node, false, handlers)?;
    if let Some(handler) = handlers.get(tag) {
        return handler_result(py, handler.call1(py, (value,))?, is_key);
    }
    make_yaml_node(py, value, Some(&tags::public_name(&tag.suffix)))
}

fn handler_result(py: Python<'_>, value: Py<PyAny>, is_key: bool) -> Result<Py<PyAny>> {
    if is_key && handler_result_needs_wrap(value.bind(py))? {
        return make_yaml_node(py, value, None);
    }
    Ok(value)
}

fn make_yaml_node(py: Python<'_>, value: Py<PyAny>, tag: Option<&str>) -> Result<Py<PyAny>> {
    let tag = tag.map(|tag| PyString::new(py, tag).unbind());
    Ok(Py::new(py, YamlNode::new_internal(py, value, tag)?)?.into_any())
}

fn abc_types(py: Python<'_>) -> Result<&(Py<PyAny>, Py<PyAny>)> {
    ABC_TYPES.get_or_try_init(py, || -> Result<(Py<PyAny>, Py<PyAny>)> {
        let abc = PyModule::import(py, "collections.abc")?;
        Ok((
            abc.getattr("Mapping")?.unbind(),
            abc.getattr("Sequence")?.unbind(),
        ))
    })
}

fn emit_yaml_documents(
    docs: &[Yaml<'_>],
    multi: bool,
    width: Option<usize>,
) -> std::result::Result<String, saphyr::EmitError> {
    let mut output = String::new();
    let mut emitter = YamlEmitter::new(&mut output);
    emitter.string_wrap_width(width);
    if multi {
        emitter.dump_docs(docs)?;
    } else {
        emitter.dump(&docs[0])?;
    }
    Ok(output)
}

fn format_yaml_impl<'a>(
    py: Python<'_>,
    value: &Yaml<'a>,
    multi: bool,
    width: Option<usize>,
) -> Result<String> {
    let emit = |docs: &[Yaml<'a>], multi: bool| {
        if should_release_gil_for_emit(value, multi) {
            py.detach(|| emit_yaml_documents(docs, multi, width))
        } else {
            emit_yaml_documents(docs, multi, width)
        }
    };
    if multi {
        match value {
            Yaml::Sequence(seq) => {
                if seq.is_empty() {
                    return Ok(String::from("---\n"));
                }
                emit(seq, true).map_err(|err| PyValueError::new_err(err.to_string()))
            }
            Yaml::Value(Scalar::Null) => Ok(String::from("---\n")),
            _ => Err(PyTypeError::new_err(
                "`value` must be a sequence when `multi=True`",
            )),
        }
    } else {
        emit(std::slice::from_ref(value), false)
            .map_err(|err| PyValueError::new_err(err.to_string()))
    }
}

fn slice_from_char_offset(s: &str, chars: usize) -> &str {
    if chars == 0 {
        return s;
    }
    match s.char_indices().nth(chars) {
        Some((idx, _)) => &s[idx..],
        None => "",
    }
}

enum WriteError {
    Call(PyErr),
    Contract(PyErr),
}

impl WriteError {
    fn into_pyerr(self) -> PyErr {
        match self {
            WriteError::Call(err) | WriteError::Contract(err) => err,
        }
    }
}

enum WriteStep {
    Done,
    Partial(usize),
}

fn write_text_step(
    py: Python<'_>,
    writer: &Py<PyAny>,
    content: &str,
) -> std::result::Result<WriteStep, WriteError> {
    let result = writer.call1(py, (content,)).map_err(WriteError::Call)?;
    if result.is_none(py) {
        return Ok(WriteStep::Done);
    }
    let written: isize = result.extract(py).map_err(|_| {
        WriteError::Contract(PyTypeError::new_err(
            "writer.write() must return int or None to support partial writes",
        ))
    })?;
    if written <= 0 {
        return Err(WriteError::Contract(PyIOError::new_err(
            "writer.write() returned 0; output may be truncated",
        )));
    }
    Ok(WriteStep::Partial(written as usize))
}

fn write_all_text(
    py: Python<'_>,
    writer: &Py<PyAny>,
    content: &str,
) -> std::result::Result<(), WriteError> {
    let mut remaining = content;
    while !remaining.is_empty() {
        match write_text_step(py, writer, remaining)? {
            WriteStep::Done => return Ok(()),
            WriteStep::Partial(written) => {
                remaining = slice_from_char_offset(remaining, written);
            }
        }
    }
    Ok(())
}

fn write_to_stdout(py: Python<'_>, content: &str) -> Result<()> {
    let ptr = unsafe { ffi::PySys_GetObject(c"stdout".as_ptr()) };
    if ptr.is_null() {
        return write_to_stdout_fallback(py, content);
    }

    let stdout = unsafe { Bound::from_borrowed_ptr(py, ptr) };
    if stdout.is_none() {
        return write_to_stdout_fallback(py, content);
    }

    match stdout.getattr("write") {
        Ok(write) => {
            let writer = write.unbind();
            if write_all_text(py, &writer, content).is_err() {
                return write_to_stdout_fallback(py, content);
            }
        }
        Err(_) => {
            return write_to_stdout_fallback(py, content);
        }
    }

    // Best-effort flush; never raise for malformed stdout.
    if let Ok(flush) = stdout.getattr("flush") {
        if !flush.is_none() {
            let _ = flush.call0();
        }
    }

    Ok(())
}

fn write_to_stdout_fallback(py: Python<'_>, content: &str) -> Result<()> {
    py.detach(|| {
        let mut stdout = io::stdout();
        stdout.write_all(content.as_bytes())?;
        stdout.flush()
    })
    .map_err(|err| PyIOError::new_err(format!("failed to write to stdout: {err}")))
}

fn float_to_yaml_scalar(f: f64) -> Yaml<'static> {
    Yaml::Value(Scalar::FloatingPoint(f.into()))
}

struct PyStringArena {
    strings: UnsafeCell<Vec<Py<PyString>>>,
}

impl PyStringArena {
    fn new() -> Self {
        Self {
            strings: UnsafeCell::new(Vec::new()),
        }
    }

    fn borrow<'a>(&'a self, value: &Bound<'_, PyString>) -> Result<&'a str> {
        let text = value.to_str()?;

        // Keep a strong reference to the Python string so its cached UTF-8 buffer remains alive
        // while we emit YAML without the GIL.
        let owned = value.as_unbound().clone_ref(value.py());
        unsafe { (&mut *self.strings.get()).push(owned) };

        // SAFETY: `PyString::to_str()` returns an `&str` tied to the lifetime of the GIL token.
        // For YAML emitting we may temporarily release the GIL (`py.detach`), but we never call
        // back into the Python C-API while detached. Unicode objects are immutable, and the C-API
        // contract for UTF-8 access guarantees the returned buffer remains valid until the
        // Unicode object is deallocated. By storing a strong reference in `self`, we guarantee
        // the object outlives the returned `&str`, so it is safe to extend the lifetime to `'a`.
        Ok(unsafe { std::mem::transmute::<&str, &'a str>(text) })
    }
}

// A key and all its descendants share a flag that records any bare ! tag.
// Outside a key there is no flag.
fn py_to_yaml<'a>(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    arena: &'a PyStringArena,
    key: Option<&Cell<bool>>,
) -> Result<Yaml<'a>> {
    if obj.is_none() {
        return Ok(Yaml::Value(Scalar::Null));
    }

    if obj.is_exact_instance_of::<PyBool>() {
        let b: bool = obj.extract()?;
        return Ok(Yaml::Value(Scalar::Boolean(b)));
    }

    if obj.is_exact_instance_of::<PyInt>() {
        let i: i128 = obj.extract()?;
        if i < i64::MIN as i128 || i > i64::MAX as i128 {
            return Err(PyValueError::new_err("integer out of range for YAML"));
        }
        return Ok(Yaml::Value(Scalar::Integer(i as i64)));
    }

    if obj.is_exact_instance_of::<PyFloat>() {
        let f: f64 = obj.extract()?;
        return Ok(float_to_yaml_scalar(f));
    }

    if obj.is_exact_instance_of::<PyString>() {
        let s: &Bound<'_, PyString> = obj.cast()?;
        return Ok(Yaml::Value(Scalar::String(Cow::Borrowed(arena.borrow(s)?))));
    }

    if obj.is_instance_of::<PyBytes>() || obj.is_instance_of::<PyByteArray>() {
        return Err(PyTypeError::new_err(
            "bytes and bytearray are not supported for YAML conversion; use str for binary data",
        ));
    }

    if let Ok(dict) = obj.cast::<PyDict>() {
        let mut bare = BareKeys::default();
        let mut mapping = Mapping::with_capacity(dict.len());
        for (key_obj, value_obj) in dict.iter() {
            let key_yaml = py_to_yaml(py, &key_obj, arena, Some(&bare.current))?;
            let value_yaml = py_to_yaml(py, &value_obj, arena, key)?;
            bare.check(&key_yaml)?;
            if mapping.insert(key_yaml, value_yaml).is_some() {
                return Err(PyValueError::new_err("duplicate mapping key"));
            }
        }
        return bare.finish(mapping, key);
    }

    if let Ok(list) = obj.cast::<PyList>() {
        let mut values = Vec::with_capacity(list.len());
        for item in list.iter() {
            values.push(py_to_yaml(py, &item, arena, key)?);
        }
        return Ok(Yaml::Sequence(values));
    }

    if let Ok(tuple) = obj.cast::<PyTuple>() {
        let mut values = Vec::with_capacity(tuple.len());
        for item in tuple.iter() {
            values.push(py_to_yaml(py, &item, arena, key)?);
        }
        return Ok(Yaml::Sequence(values));
    }

    if let Ok(wrapper) = obj.cast::<YamlNode>() {
        let wrapper = wrapper.borrow();
        let inner = py_to_yaml(py, wrapper.value.bind(py), arena, key)?;
        return match &wrapper.tag {
            Some(tag) => apply_tag(tag.bind(py).to_str()?, inner, key),
            None => Ok(inner),
        };
    }

    if let Ok(seq) = obj.cast::<PySequence>() {
        if obj.cast::<PyString>().is_err() {
            let len = seq.len()?;
            let mut values = Vec::with_capacity(len);
            for idx in 0..len {
                let item = seq.get_item(idx)?;
                values.push(py_to_yaml(py, &item, arena, key)?);
            }
            return Ok(Yaml::Sequence(values));
        }
    }

    let (mapping_cls, sequence_cls) = abc_types(py)?;
    if obj.is_instance(mapping_cls.bind(py))? {
        let items = obj.getattr("items")?.call0()?;
        let iter = PyIterator::from_object(items.as_any())?;
        let mut bare = BareKeys::default();
        let mut mapping = Mapping::new();
        for item in iter {
            let pair = item?;
            let tuple: Bound<'_, PyTuple> = pair
                .cast_into()
                .map_err(|_| PyTypeError::new_err("mapping items must be (key, value) pairs"))?;
            if tuple.len() != 2 {
                return Err(PyTypeError::new_err(
                    "mapping items must be (key, value) pairs",
                ));
            }
            let key_yaml = py_to_yaml(py, &tuple.get_item(0)?, arena, Some(&bare.current))?;
            let value_yaml = py_to_yaml(py, &tuple.get_item(1)?, arena, key)?;
            bare.check(&key_yaml)?;
            if mapping.insert(key_yaml, value_yaml).is_some() {
                return Err(PyValueError::new_err("duplicate mapping key"));
            }
        }
        return bare.finish(mapping, key);
    }

    if obj.is_instance(sequence_cls.bind(py))?
        && !obj.is_instance_of::<PyString>()
        && !obj.is_instance_of::<PyBytes>()
        && !obj.is_instance_of::<PyByteArray>()
    {
        let iter = PyIterator::from_object(obj.as_any())?;
        let mut values = Vec::new();
        for item in iter {
            values.push(py_to_yaml(py, &item?, arena, key)?);
        }
        return Ok(Yaml::Sequence(values));
    }

    if let Ok(i) = obj.extract::<i128>() {
        if i < i64::MIN as i128 || i > i64::MAX as i128 {
            return Err(PyValueError::new_err("integer out of range for YAML"));
        }
        return Ok(Yaml::Value(Scalar::Integer(i as i64)));
    }

    if let Ok(f) = obj.extract::<f64>() {
        return Ok(float_to_yaml_scalar(f));
    }

    if let Ok(s) = obj.cast::<PyString>() {
        return Ok(Yaml::Value(Scalar::String(Cow::Borrowed(arena.borrow(s)?))));
    }

    Err(PyTypeError::new_err("unsupported type for YAML conversion"))
}

// Handlers can observe a bare !, but the default reader ignores it. Keep
// the original keys for emission and strip ! only from affected keys for
// duplicate detection.
#[derive(Default)]
struct BareKeys<'a> {
    current: Cell<bool>,
    plain: Option<HashSet<Yaml<'a>>>,
}

impl<'a> BareKeys<'a> {
    #[inline]
    fn check(&mut self, key: &Yaml<'a>) -> Result<()> {
        if !self.current.get() {
            return Ok(());
        }
        self.current.set(false);
        let seen = self.plain.get_or_insert_with(HashSet::new);
        if !seen.insert(without_bare_tags(key)) {
            return Err(PyValueError::new_err("duplicate mapping key"));
        }
        Ok(())
    }

    fn finish(self, mapping: Mapping<'a>, parent_key: Option<&Cell<bool>>) -> Result<Yaml<'a>> {
        if let Some(keys) = self.plain {
            // An equivalent untagged key may come before or after the tagged one.
            if keys.iter().any(|k| mapping.contains_key(k)) {
                return Err(PyValueError::new_err("duplicate mapping key"));
            }
            // This mapping can itself be part of a key.
            if let Some(parent) = parent_key {
                parent.set(true);
            }
        }
        Ok(Yaml::Mapping(mapping))
    }
}

fn without_bare_tags<'a>(node: &Yaml<'a>) -> Yaml<'a> {
    match node {
        Yaml::Tagged(tag, inner) if tag.suffix.is_empty() => without_bare_tags(inner),
        Yaml::Tagged(tag, inner) => Yaml::Tagged(tag.clone(), Box::new(without_bare_tags(inner))),
        Yaml::Sequence(items) => Yaml::Sequence(items.iter().map(without_bare_tags).collect()),
        Yaml::Mapping(items) => Yaml::Mapping(
            items
                .iter()
                .map(|(k, v)| (without_bare_tags(k), without_bare_tags(v)))
                .collect(),
        ),
        _ => node.clone(),
    }
}

fn apply_tag<'a>(name: &str, node: Yaml<'a>, key: Option<&Cell<bool>>) -> Result<Yaml<'a>> {
    let kind = match node {
        Yaml::Sequence(_) => "sequence",
        Yaml::Mapping(_) => "mapping",
        Yaml::Value(_) => "scalar",
        _ => return Err(PyValueError::new_err("a YAML node cannot have two tags")),
    };
    let tag = tags::parse(name, kind).map_err(PyValueError::new_err)?;
    let core = tag.is_yaml_core_schema();
    // Built-in tags resolve to plain values. In a key, custom scalars
    // also need the same text the reader will compare, even inside a
    // sequence or mapping. This avoids re-parsing keys after emission.
    let node = match node {
        Yaml::Value(scalar) if core || key.is_some() => {
            let text = emitter::scalar_text(scalar);
            if core {
                let scalar =
                    Scalar::parse_from_cow_and_metadata(text, ScalarStyle::Plain, Some(&tag))
                        .ok_or_else(|| PyValueError::new_err("invalid YAML scalar value"))?;
                return Ok(Yaml::Value(scalar));
            }
            Yaml::Value(Scalar::String(text))
        }
        _ => node,
    };
    if core {
        return Ok(node);
    }
    if tag.suffix == "!" {
        if let Some(has_bare_tag) = key {
            has_bare_tag.set(true);
        }
    }
    let output = tags::for_output(&tag.suffix);
    Ok(Yaml::Tagged(Cow::Owned(output), Box::new(node)))
}

#[pymodule]
pub fn yaml12(_py: Python<'_>, m: &Bound<'_, PyModule>) -> Result<()> {
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    m.add_class::<YamlNode>()?;
    m.add_function(wrap_pyfunction!(parse_yaml, m)?)?;
    m.add_function(wrap_pyfunction!(read_yaml, m)?)?;
    m.add_function(wrap_pyfunction!(format_yaml, m)?)?;
    m.add_function(wrap_pyfunction!(write_yaml, m)?)?;
    m.add_function(wrap_pyfunction!(_dbg_yaml, m)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyo3::types::{PyDict, PyList, PyModule};
    use std::sync::Mutex;

    static PY_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn init_test_module(py: Python<'_>) -> PyResult<Bound<'_, PyModule>> {
        let module = PyModule::new(py, "yaml12_test")?;
        super::yaml12(py, &module)?;
        Ok(module)
    }

    #[test]
    fn gil_release_thresholds_are_consistent() {
        assert!(!should_release_gil_for_parse(GIL_RELEASE_MIN_PARSE_LEN - 1));
        assert!(should_release_gil_for_parse(GIL_RELEASE_MIN_PARSE_LEN));

        let small_multi = Yaml::Sequence(vec![
            Yaml::Value(Scalar::Null);
            GIL_RELEASE_MIN_EMIT_DOCS - 1
        ]);
        let big_multi = Yaml::Sequence(vec![Yaml::Value(Scalar::Null); GIL_RELEASE_MIN_EMIT_DOCS]);
        assert!(!should_release_gil_for_emit(&small_multi, true));
        assert!(should_release_gil_for_emit(&big_multi, true));

        let mut big_map = Mapping::with_capacity(GIL_RELEASE_MIN_EMIT_COLLECTION_LEN);
        for idx in 0..GIL_RELEASE_MIN_EMIT_COLLECTION_LEN {
            big_map.insert(
                Yaml::Value(Scalar::Integer(idx as i64)),
                Yaml::Value(Scalar::Null),
            );
        }
        let small_map = Yaml::Mapping(Mapping::with_capacity(
            GIL_RELEASE_MIN_EMIT_COLLECTION_LEN - 1,
        ));
        let big_map_yaml = Yaml::Mapping(big_map);
        assert!(!should_release_gil_for_emit(&small_map, false));
        assert!(should_release_gil_for_emit(&big_map_yaml, false));
    }

    #[test]
    fn parse_simple_mapping() -> PyResult<()> {
        let _guard = PY_TEST_LOCK.lock().expect("python test lock poisoned");
        Python::initialize();
        Python::attach(|py| {
            let module = init_test_module(py)?;
            let parse = module.getattr("parse_yaml")?;
            let obj = parse.call1(("foo: 1\nbar: true",))?;
            let mapping: Bound<'_, PyDict> = obj.cast_into()?;
            let foo = mapping
                .get_item("foo")?
                .expect("foo key should be present")
                .extract::<i64>()?;
            let bar = mapping
                .get_item("bar")?
                .expect("bar key should be present")
                .extract::<bool>()?;
            assert_eq!(foo, 1);
            assert!(bar);
            Ok(())
        })
    }

    #[test]
    fn roundtrip_multi_documents() -> PyResult<()> {
        let _guard = PY_TEST_LOCK.lock().expect("python test lock poisoned");
        Python::initialize();
        Python::attach(|py| {
            let module = init_test_module(py)?;
            let format_yaml = module.getattr("format_yaml")?;
            let parse_yaml = module.getattr("parse_yaml")?;

            let docs = PyList::new(py, ["first", "second"])?;
            let yaml = format_yaml.call1((docs, true))?.extract::<String>()?;
            assert!(
                yaml.starts_with("---"),
                "expected multi-doc stream to start with document marker"
            );
            assert!(
                !yaml.lines().any(|line| line == "..."),
                "expected multi-doc stream to omit optional end markers"
            );

            let parsed = parse_yaml.call1((yaml.as_str(), true))?;
            let list: Bound<'_, PyList> = parsed.cast_into()?;
            assert_eq!(list.len(), 2);
            assert_eq!(list.get_item(0)?.extract::<String>()?, "first");
            assert_eq!(list.get_item(1)?.extract::<String>()?, "second");
            Ok(())
        })
    }

    #[test]
    fn preserves_non_core_tags() -> PyResult<()> {
        let _guard = PY_TEST_LOCK.lock().expect("python test lock poisoned");
        Python::initialize();
        Python::attach(|py| {
            let module = init_test_module(py)?;
            let parse_yaml = module.getattr("parse_yaml")?;
            let format_yaml = module.getattr("format_yaml")?;
            let yaml_cls = module.getattr("Yaml")?;

            let parsed = parse_yaml.call1(("!foo 1",))?;
            assert!(parsed.is_instance(&yaml_cls)?);
            assert_eq!(parsed.getattr("tag")?.extract::<String>()?, "!foo");
            assert_eq!(parsed.getattr("value")?.extract::<String>()?, "1");

            let tagged = yaml_cls.call1((2, "!bar"))?;
            let yaml = format_yaml.call1((tagged,))?.extract::<String>()?;
            assert!(yaml.starts_with("!bar "));
            let reparsed = parse_yaml.call1((yaml.as_str(),))?;
            assert!(reparsed.is_instance(&yaml_cls)?);
            assert_eq!(reparsed.getattr("tag")?.extract::<String>()?, "!bar");
            assert_eq!(reparsed.getattr("value")?.extract::<String>()?, "2");
            Ok(())
        })
    }
}
