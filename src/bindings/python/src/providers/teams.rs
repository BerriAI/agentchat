//! Teams SDK authentication and continuation I/O driven from Rust.
use crate::{
    convert, host,
    runtime::{call, copy, exit_scope, none},
};
use agentchat_providers::teams as policy;
use pyo3::{
    exceptions::{
        PyAttributeError, PyModuleNotFoundError, PyPermissionError, PyRuntimeError, PyTypeError,
        PyValueError,
    },
    prelude::*,
    types::{PyDict, PyList, PyTuple, PyType},
};
type Object = Py<PyAny>;
type Output = PyResult<Object>;
fn sdk(py: Python<'_>) -> PyResult<Bound<'_, PyModule>> {
    py.import("microsoft_agents.hosting.aiohttp").map_err(|e| {
        if e.is_instance_of::<PyModuleNotFoundError>(py) {
            PyModuleNotFoundError::new_err(
                "Install Teams support with: pip install 'agentchat[teams]'",
            )
        } else {
            e
        }
    })
}
#[pyfunction]
pub fn load_teams(py: Python<'_>) -> Output {
    sdk(py)?;
    Ok(py.get_type::<Teams>().into_any().unbind())
}
#[pyfunction]
fn teams_getattr(py: Python<'_>, name: &str) -> Output {
    if name == "Teams" || name == "TeamsError" {
        Ok(py
            .import("agentchat.channels.teams.adapter")?
            .getattr(name)?
            .unbind())
    } else {
        Err(PyAttributeError::new_err(format!(
            "module 'agentchat.channels.teams' has no attribute {name:?}"
        )))
    }
}
#[pyfunction]
fn teams_dir() -> Vec<&'static str> {
    vec!["Teams", "TeamsError"]
}
#[pyfunction]
#[pyo3(signature=(event,*,app_id,tenant_id))]
fn teams_normalize(
    py: Python<'_>,
    event: &Bound<'_, PyAny>,
    app_id: &str,
    tenant_id: &str,
) -> Output {
    match policy::normalize(&convert::to_json(event)?, app_id, tenant_id) {
        Some(message) => convert::to_message(py, &message),
        None => Ok(py.None()),
    }
}
#[pyfunction]
fn teams_text_payload(content: &Bound<'_, PyAny>) -> PyResult<String> {
    let value = content
        .extract::<String>()
        .map_err(|_| PyValueError::new_err("Teams replies require nonempty text"))?;
    policy::text_payload(&value).map_err(PyValueError::new_err)?;
    Ok(value)
}
fn http_error(py: Python<'_>, name: &str, text: Option<&str>) -> PyErr {
    let result = || -> PyResult<PyErr> {
        let kw = PyDict::new(py);
        if let Some(text) = text {
            kw.set_item("text", text)?;
        }
        Ok(PyErr::from_value(
            py.import("aiohttp.web")?
                .getattr(name)?
                .call((), Some(&kw))?,
        ))
    };
    result().unwrap_or_else(|e| e)
}
#[pyclass(
    name = "_TeamsBase",
    dict,
    weakref,
    subclass,
    module = "agentchat._native"
)]
pub struct Teams {
    // A tracked Python object may be visited while CPython is allocating its
    // dictionary, before PyO3 installs the Rust payload. The zeroed state is valid.
    inner: Option<Box<TeamsState>>,
}
pub struct TeamsState {
    _app_id: String,
    _tenant_id: String,
    _host: String,
    _port: u16,
    _auth: Object,
    _hosts: Object,
    _adapter: Object,
    _runner: Object,
    _delivery: Object,
    _stopped: Object,
    _close_lock: Object,
    _closed: bool,
}
impl std::ops::Deref for Teams {
    type Target = TeamsState;
    fn deref(&self) -> &Self::Target {
        self.inner.as_deref().expect("initialized native provider")
    }
}
impl std::ops::DerefMut for Teams {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.inner
            .as_deref_mut()
            .expect("initialized native provider")
    }
}

impl Teams {
    fn validate_url(&self, py: Python<'_>, url: &str) -> PyResult<()> {
        policy::validate_service_url(url, true).map_err(PyValueError::new_err)?;
        let allowed = self
            ._hosts
            .bind(py)
            .call_method1("is_allowed", (url,))?
            .is_truthy()?;
        policy::validate_service_url(url, allowed).map_err(PyValueError::new_err)
    }
    /// The verified token must be the Bot Connector's own, for this activity's service URL.
    fn connector(claims: &Bound<'_, PyAny>, url: &str) -> PyResult<()> {
        let claim = |name: &str| -> Option<String> {
            let value = claims.call_method1("get_claim_value", (name,)).ok()?;
            value.extract().ok()
        };
        policy::connector_token(claim("iss").as_deref(), claim("serviceurl").as_deref(), url)
            .map_err(PyPermissionError::new_err)
    }
}
pyo3::create_exception!(
    agentchat._native,
    TeamsError,
    PyRuntimeError,
    "Microsoft refused a reply, or was never reached, so the reply was not sent."
);
/// A reply Microsoft answered with an error, or that never reached it, as `TeamsError`.
/// Anything else leaves the outcome unknown and is raised unchanged.
fn refused(error: PyErr) -> PyErr {
    Python::attach(|py| {
        let typed = || -> PyResult<Option<PyErr>> {
            let aiohttp = py.import("aiohttp")?;
            let value = error.value(py);
            let (status, wait) = if value.is_instance(&aiohttp.getattr("ClientResponseError")?)? {
                let status = value.getattr("status")?.extract::<u16>()?;
                let header = value
                    .getattr("headers")?
                    .call_method1("get", ("Retry-After",))
                    .ok()
                    .and_then(|v| v.extract::<String>().ok());
                (Some(status), policy::retry_after(status, header.as_deref()))
            } else if value.is_instance(&aiohttp.getattr("ClientConnectorError")?)? {
                (None, Some(30.0)) // The request never reached Microsoft.
            } else {
                return Ok(None);
            };
            let raised = TeamsError::new_err(match status {
                Some(status) => format!("Teams refused the reply with HTTP {status}"),
                None => "Teams was not reached".to_owned(),
            });
            raised.value(py).setattr("status", status)?;
            raised.value(py).setattr("retry_after", wait)?;
            raised.set_cause(py, Some(error.clone_ref(py)));
            Ok(Some(raised))
        };
        typed().ok().flatten().unwrap_or(error)
    })
}
#[pymethods]
impl Teams {
    #[getter(_app_id)]
    fn get_app_id(&self) -> PyResult<String> {
        let state = self
            .inner
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        Ok(state._app_id.clone())
    }
    #[setter(_app_id)]
    fn set_app_id(&mut self, value: String) -> PyResult<()> {
        let state = self
            .inner
            .as_mut()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        state._app_id = value;
        Ok(())
    }
    #[getter(_tenant_id)]
    fn get_tenant_id(&self) -> PyResult<String> {
        let state = self
            .inner
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        Ok(state._tenant_id.clone())
    }
    #[setter(_tenant_id)]
    fn set_tenant_id(&mut self, value: String) -> PyResult<()> {
        let state = self
            .inner
            .as_mut()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        state._tenant_id = value;
        Ok(())
    }
    #[getter(_host)]
    fn get_host(&self) -> PyResult<String> {
        let state = self
            .inner
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        Ok(state._host.clone())
    }
    #[setter(_host)]
    fn set_host(&mut self, value: String) -> PyResult<()> {
        let state = self
            .inner
            .as_mut()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        state._host = value;
        Ok(())
    }
    #[getter(_port)]
    fn get_port(&self) -> PyResult<u16> {
        let state = self
            .inner
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        Ok(state._port)
    }
    #[setter(_port)]
    fn set_port(&mut self, value: u16) -> PyResult<()> {
        let state = self
            .inner
            .as_mut()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        state._port = value;
        Ok(())
    }
    #[getter(_auth)]
    fn get_auth(&self, py: Python<'_>) -> PyResult<Object> {
        let state = self
            .inner
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        Ok(state._auth.clone_ref(py))
    }
    #[setter(_auth)]
    fn set_auth(&mut self, value: Object) -> PyResult<()> {
        let state = self
            .inner
            .as_mut()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        state._auth = value;
        Ok(())
    }
    #[getter(_hosts)]
    fn get_hosts(&self, py: Python<'_>) -> PyResult<Object> {
        let state = self
            .inner
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        Ok(state._hosts.clone_ref(py))
    }
    #[setter(_hosts)]
    fn set_hosts(&mut self, value: Object) -> PyResult<()> {
        let state = self
            .inner
            .as_mut()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        state._hosts = value;
        Ok(())
    }
    #[getter(_adapter)]
    fn get_adapter(&self, py: Python<'_>) -> PyResult<Object> {
        let state = self
            .inner
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        Ok(state._adapter.clone_ref(py))
    }
    #[setter(_adapter)]
    fn set_adapter(&mut self, value: Object) -> PyResult<()> {
        let state = self
            .inner
            .as_mut()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        state._adapter = value;
        Ok(())
    }
    #[getter(_runner)]
    fn get_runner(&self, py: Python<'_>) -> PyResult<Object> {
        let state = self
            .inner
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        Ok(state._runner.clone_ref(py))
    }
    #[setter(_runner)]
    fn set_runner(&mut self, value: Object) -> PyResult<()> {
        let state = self
            .inner
            .as_mut()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        state._runner = value;
        Ok(())
    }
    #[getter(_delivery)]
    fn get_delivery(&self, py: Python<'_>) -> PyResult<Object> {
        let state = self
            .inner
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        Ok(state._delivery.clone_ref(py))
    }
    #[setter(_delivery)]
    fn set_delivery(&mut self, value: Object) -> PyResult<()> {
        let state = self
            .inner
            .as_mut()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        state._delivery = value;
        Ok(())
    }
    #[getter(_stopped)]
    fn get_stopped(&self, py: Python<'_>) -> PyResult<Object> {
        let state = self
            .inner
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        Ok(state._stopped.clone_ref(py))
    }
    #[setter(_stopped)]
    fn set_stopped(&mut self, value: Object) -> PyResult<()> {
        let state = self
            .inner
            .as_mut()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        state._stopped = value;
        Ok(())
    }
    #[getter(_close_lock)]
    fn get_close_lock(&self, py: Python<'_>) -> PyResult<Object> {
        let state = self
            .inner
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        Ok(state._close_lock.clone_ref(py))
    }
    #[setter(_close_lock)]
    fn set_close_lock(&mut self, value: Object) -> PyResult<()> {
        let state = self
            .inner
            .as_mut()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        state._close_lock = value;
        Ok(())
    }
    #[getter(_closed)]
    fn get_closed(&self) -> PyResult<bool> {
        let state = self
            .inner
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        Ok(state._closed)
    }
    #[setter(_closed)]
    fn set_closed(&mut self, value: bool) -> PyResult<()> {
        let state = self
            .inner
            .as_mut()
            .ok_or_else(|| PyRuntimeError::new_err("Native provider has been cleared"))?;
        state._closed = value;
        Ok(())
    }
    fn __traverse__(&self, visit: pyo3::PyVisit<'_>) -> Result<(), pyo3::PyTraverseError> {
        if let Some(state) = self.inner.as_ref() {
            visit.call(&state._auth)?;
            visit.call(&state._hosts)?;
            visit.call(&state._adapter)?;
            visit.call(&state._runner)?;
            visit.call(&state._delivery)?;
            visit.call(&state._stopped)?;
            visit.call(&state._close_lock)?;
        }
        Ok(())
    }
    fn __clear__(&mut self) {
        self.inner = None;
    }
    #[new]
    #[pyo3(signature=(*_args, **_kwargs))]
    fn new(_args: &Bound<'_, PyTuple>, _kwargs: Option<&Bound<'_, PyDict>>) -> Self {
        Self { inner: None }
    }
    #[pyo3(signature=(*,app_id,app_password,tenant_id,host="127.0.0.1",port=3978,adapter=None,max_pending_events=64,shutdown_timeout=20.0))]
    #[allow(clippy::too_many_arguments)]
    fn initialize(
        slf: Py<Self>,
        py: Python<'_>,
        app_id: String,
        app_password: String,
        tenant_id: String,
        host: &str,
        port: u16,
        adapter: Option<Object>,
        max_pending_events: usize,
        shutdown_timeout: f64,
    ) -> PyResult<()> {
        if [&app_id, &app_password, &tenant_id]
            .iter()
            .any(|v| agentchat_providers::wire::strip(v).is_empty())
        {
            return Err(PyValueError::new_err(
                "Teams app_id, app_password, and tenant_id are required",
            ));
        }
        let module = sdk(py)?;
        let core = py.import("microsoft_agents.hosting.core")?;
        let args = PyDict::new(py);
        args.set_item("client_id", &app_id)?;
        args.set_item("client_secret", app_password)?;
        args.set_item("tenant_id", &tenant_id)?;
        args.set_item("anonymous_allowed", false)?;
        args.set_item("validate_issuer", true)?;
        let auth = core
            .getattr("AgentAuthConfiguration")?
            .call((), Some(&args))?
            .unbind();
        let args = PyDict::new(py);
        args.set_item("enabled", true)?;
        let hosts = core
            .getattr("OutboundHostValidator")?
            .call((), Some(&args))?
            .unbind();
        let adapter = match adapter {
            Some(v) => v,
            None => {
                let connections = PyDict::new(py);
                connections.set_item("SERVICE_CONNECTION", auth.bind(py))?;
                let args = PyDict::new(py);
                args.set_item("connections_configurations", connections)?;
                let manager = py
                    .import("microsoft_agents.authentication.msal")?
                    .getattr("MsalConnectionManager")?
                    .call((), Some(&args))?;
                let args = PyDict::new(py);
                args.set_item("connection_manager", manager)?;
                args.set_item("host_validator", hosts.bind(py))?;
                module
                    .getattr("CloudAdapter")?
                    .call((), Some(&args))?
                    .unbind()
            }
        };
        let asyncio = py.import("asyncio")?;
        slf.borrow_mut(py).inner = Some(Box::new(TeamsState {
            _app_id: app_id,
            _tenant_id: tenant_id,
            _host: host.into(),
            _port: port,
            _auth: auth,
            _hosts: hosts,
            _adapter: adapter,
            _runner: py.None(),
            _delivery: py
                .import("agentchat._delivery")?
                .getattr("DeliveryTasks")?
                .call1((max_pending_events, shutdown_timeout))?
                .unbind(),
            _stopped: asyncio.getattr("Event")?.call0()?.unbind(),
            _close_lock: asyncio.getattr("Lock")?.call0()?.unbind(),
            _closed: false,
        }));
        let callback = host::callback(py, slf.bind(py).getattr("_turn_error")?.unbind())?;
        slf.borrow(py)
            ._adapter
            .bind(py)
            .setattr("on_turn_error", callback)?;
        Ok(())
    }
    #[classattr]
    fn name() -> &'static str {
        "teams"
    }
    #[classmethod]
    fn from_env(cls: &Bound<'_, PyType>) -> Output {
        let py = cls.py();
        let env = py.import("os")?;
        let kw = PyDict::new(py);
        for (key, arg) in [
            ("TEAMS_APP_ID", "app_id"),
            ("TEAMS_APP_PASSWORD", "app_password"),
            ("TEAMS_TENANT_ID", "tenant_id"),
        ] {
            let value = env.call_method1("getenv", (key,))?;
            if !value.is_truthy()? {
                return Err(PyRuntimeError::new_err(
                    "TEAMS_APP_ID, TEAMS_APP_PASSWORD, TEAMS_TENANT_ID are required",
                ));
            }
            kw.set_item(arg, value)?;
        }
        kw.set_item(
            "host",
            env.call_method1("getenv", ("TEAMS_HOST", "127.0.0.1"))?,
        )?;
        kw.set_item(
            "port",
            py.import("builtins")?
                .getattr("int")?
                .call1((env.call_method1("getenv", ("TEAMS_PORT", "3978"))?,))?,
        )?;
        Ok(cls.call((), Some(&kw))?.unbind())
    }
    fn bind(&self, py: Python<'_>, receiver: Object) -> PyResult<()> {
        self._delivery.bind(py).setattr("receiver", receiver)
    }
    fn create_app(slf: Py<Self>, py: Python<'_>) -> Output {
        let args = PyDict::new(py);
        args.set_item(
            "middlewares",
            PyList::new(py, [sdk(py)?.getattr("jwt_authorization_middleware")?])?,
        )?;
        let app = py
            .import("aiohttp.web")?
            .getattr("Application")?
            .call((), Some(&args))?;
        app.set_item("agent_configuration", slf.borrow(py)._auth.bind(py))?;
        let callback = host::callback(py, slf.bind(py).getattr("_handle_request")?.unbind())?;
        app.getattr("router")?
            .call_method1("add_post", ("/api/messages", callback))?;
        Ok(app.unbind())
    }
    fn run(slf: Py<Self>, py: Python<'_>) -> Output {
        host::coroutine(py, async move {
            let runner = Python::attach(|py| {
                slf.borrow(py)
                    ._delivery
                    .bind(py)
                    .call_method0("check_bound")?;
                let app = slf.bind(py).call_method0("create_app")?;
                let kw = PyDict::new(py);
                kw.set_item("access_log", py.None())?;
                let runner = py
                    .import("aiohttp.web")?
                    .getattr("AppRunner")?
                    .call((app,), Some(&kw))?
                    .unbind();
                slf.borrow_mut(py)._runner = runner.clone_ref(py);
                Ok::<_, PyErr>(runner)
            })?;
            let result = async {
                call(copy(&runner), "setup", vec![], vec![]).await?;
                let site = Python::attach(|py| {
                    let this = slf.borrow(py);
                    Ok::<_, PyErr>(
                        py.import("aiohttp.web")?
                            .getattr("TCPSite")?
                            .call1((runner, &this._host, this._port))?
                            .unbind(),
                    )
                })?;
                call(site, "start", vec![], vec![]).await?;
                let stopped = Python::attach(|py| slf.borrow(py)._stopped.clone_ref(py));
                call(stopped, "wait", vec![], vec![]).await?;
                Ok(none())
            }
            .await;
            call(slf.into_any(), "close", vec![], vec![]).await?;
            result
        })
    }
    fn close(slf: Py<Self>, py: Python<'_>) -> Output {
        host::coroutine(py, async move {
            let lock = Python::attach(|py| slf.borrow(py)._close_lock.clone_ref(py));
            call(copy(&lock), "__aenter__", vec![], vec![]).await?;
            let result = async {
                let objects = Python::attach(|py| {
                    let mut this = slf.borrow_mut(py);
                    if this._closed {
                        return Ok(None);
                    }
                    this._closed = true;
                    this._delivery.bind(py).setattr("closed", true)?;
                    this._stopped.bind(py).call_method0("set")?;
                    Ok::<_, PyErr>(Some((
                        this._runner.clone_ref(py),
                        this._delivery.clone_ref(py),
                    )))
                })?;
                if let Some((runner, delivery)) = objects {
                    let result = if Python::attach(|py| runner.is_none(py)) {
                        Ok(none())
                    } else {
                        call(runner, "cleanup", vec![], vec![]).await
                    };
                    call(delivery, "close", vec![], vec![]).await?;
                    result?;
                }
                Ok::<_, PyErr>(())
            }
            .await;
            exit_scope(lock, result.as_ref().err()).await?;
            result?;
            Ok(none())
        })
    }
    fn _handle_request(slf: Py<Self>, py: Python<'_>, request: Object) -> Output {
        host::coroutine(py, async move {
            Python::attach(|py| {
                if slf
                    .borrow(py)
                    ._delivery
                    .bind(py)
                    .getattr("closed")?
                    .is_truthy()?
                {
                    Err(http_error(py, "HTTPServiceUnavailable", None))
                } else {
                    Ok(())
                }
            })?;
            let result = async {
                let event = call(copy(&request), "json", vec![], vec![]).await?;
                let adapter = Python::attach(|py| {
                    let value = convert::to_json(event.bind(py))?;
                    let url = value
                        .get("serviceUrl")
                        .and_then(serde_json::Value::as_str)
                        .ok_or_else(|| PyValueError::new_err("Missing Teams service URL"))?;
                    let this = slf.borrow(py);
                    this.validate_url(py, url)?;
                    Ok::<_, PyErr>(this._adapter.clone_ref(py))
                })?;
                call(adapter, "process", vec![request, slf.into_any()], vec![]).await
            }
            .await;
            result.map_err(|e| {
                Python::attach(|py| {
                    let validation = py
                        .import("pydantic")
                        .and_then(|m| m.getattr("ValidationError"))
                        .ok()
                        .is_some_and(|t| e.is_instance(py, &t));
                    if validation
                        || e.is_instance_of::<PyValueError>(py)
                        || e.is_instance_of::<PyTypeError>(py)
                    {
                        http_error(py, "HTTPBadRequest", Some("Invalid Teams activity"))
                    } else {
                        e
                    }
                })
            })
        })
    }
    #[staticmethod]
    fn _turn_error(py: Python<'_>, _context: Object, error: Object) -> Output {
        host::coroutine(py, async move {
            Err(Python::attach(|py| PyErr::from_value(error.into_bound(py))))
        })
    }
    fn on_turn(slf: Py<Self>, py: Python<'_>, context: Object) -> Output {
        host::coroutine(py, async move {
            Python::attach(|py| {
                let kw = PyDict::new(py);
                kw.set_item("by_alias", true)?;
                kw.set_item("exclude_none", true)?;
                let event = context.bind(py).getattr("activity")?.call_method(
                    "model_dump",
                    (),
                    Some(&kw),
                )?;
                let value = convert::to_json(&event)?;
                let this = slf.borrow(py);
                let Some(message) = policy::normalize(&value, &this._app_id, &this._tenant_id)
                else {
                    return Ok(py.None());
                };
                let url = value["serviceUrl"].as_str().unwrap_or("");
                this.validate_url(py, url)?;
                Self::connector(&context.bind(py).getattr("identity")?, url).map_err(|_| {
                    http_error(
                        py,
                        "HTTPUnauthorized",
                        Some("Teams request is not authenticated"),
                    )
                })?;
                let message = convert::to_message(py, &message)?;
                if !this
                    ._delivery
                    .bind(py)
                    .call_method1("submit", (slf.clone_ref(py), message))?
                    .is_truthy()?
                {
                    return Err(http_error(
                        py,
                        "HTTPServiceUnavailable",
                        Some("Teams receiver is busy"),
                    ));
                }
                Ok(py.None())
            })
        })
    }
    fn _validate_service_url(&self, py: Python<'_>, url: &str) -> PyResult<()> {
        self.validate_url(py, url)
    }
    /// One request for a host that owns HTTP and saves the message before acknowledging.
    #[pyo3(signature=(authorization, activity))]
    fn accept(
        slf: Py<Self>,
        py: Python<'_>,
        authorization: Option<String>,
        activity: Object,
    ) -> Output {
        host::coroutine(py, async move {
            let denied = || PyPermissionError::new_err("Teams request is not authenticated");
            let pending = Python::attach(|py| {
                let mut parts = authorization.as_deref().unwrap_or("").split_whitespace();
                let token = match (parts.next(), parts.next(), parts.next()) {
                    (Some(scheme), Some(token), None) if scheme.eq_ignore_ascii_case("bearer") => {
                        token
                    }
                    _ => return Err(denied()),
                };
                let validator = py
                    .import("microsoft_agents.hosting.core")?
                    .getattr("JwtTokenValidator")?
                    .call1((slf.borrow(py)._auth.bind(py),))?;
                Ok(validator.call_method1("validate_token", (token,))?.unbind())
            })?;
            let claims = host::await_py(pending).await.map_err(|e| {
                Python::attach(|py| {
                    let rejected = py
                        .import("jwt")
                        .and_then(|m| m.getattr("PyJWTError"))
                        .is_ok_and(|t| e.is_instance(py, &t));
                    if rejected || e.is_instance_of::<PyValueError>(py) {
                        denied()
                    } else {
                        e
                    }
                })
            })?;
            Python::attach(|py| {
                let value = convert::to_json(activity.bind(py))?;
                let this = slf.borrow(py);
                let Some(message) = policy::normalize(&value, &this._app_id, &this._tenant_id)
                else {
                    return Ok(py.None());
                };
                let url = value["serviceUrl"].as_str().unwrap_or("");
                this.validate_url(py, url)?;
                Self::connector(claims.bind(py), url)?;
                convert::to_message(py, &message)
            })
        })
    }
    fn reply(slf: Py<Self>, py: Python<'_>, source: Object, content: Object) -> Output {
        host::coroutine(py, async move {
            let source_host = Python::attach(|py| source.clone_ref(py));
            let (source, content, destination, adapter, activity, callback, send) =
                Python::attach(|py| {
                    let content = teams_text_payload(content.bind(py))?;
                    let source = convert::from_message(source.bind(py))?;
                    let this = slf.borrow(py);
                    let dest =
                        policy::Destination::from_source(&source, &this._app_id, &this._tenant_id)
                            .map_err(PyValueError::new_err)?;
                    let activity_class = py
                        .import("microsoft_agents.activity")?
                        .getattr("Activity")?;
                    let activity = activity_class
                        .call_method1("model_validate", (convert::from_json(py, &dest.activity)?,))?
                        .unbind();
                    this.validate_url(py, &dest.service_url)?;
                    this._delivery.bind(py).call_method0("check_reply")?;
                    let kw = PyDict::new(py);
                    kw.set_item("type", "message")?;
                    kw.set_item("text", &content)?;
                    // The mode Microsoft recommends for model output: tables, fenced code and task lists.
                    kw.set_item("text_format", "extendedmarkdown")?;
                    let send = Py::new(
                        py,
                        TeamsSend {
                            activity: activity_class.call((), Some(&kw))?.unbind(),
                            receipt: py.None(),
                        },
                    )?;
                    let callback = host::callback(py, send.bind(py).getattr("send")?.unbind())?;
                    Ok::<_, PyErr>((
                        source,
                        content,
                        dest,
                        this._adapter.clone_ref(py),
                        activity,
                        callback,
                        send,
                    ))
                })?;
            let app_id = Python::attach(|py| {
                destination
                    .app_id
                    .clone()
                    .into_pyobject(py)
                    .map(|v| v.into_any().unbind())
            })?;
            call(
                adapter,
                "continue_conversation",
                vec![app_id, activity, callback],
                vec![],
            )
            .await
            .map_err(refused)?;
            Python::attach(|py| {
                let receipt = send
                    .borrow(py)
                    .receipt
                    .bind(py)
                    .extract::<String>()
                    .map_err(|_| {
                        PyRuntimeError::new_err("Teams did not return a message receipt")
                    })?;
                super::transport::receipt_with_metadata(
                    &source_host,
                    &destination
                        .confirmed_reply(&source, content, &receipt)
                        .map_err(PyRuntimeError::new_err)?,
                )
            })
        })
    }
}
#[pyclass]
struct TeamsSend {
    activity: Object,
    receipt: Object,
}
#[pymethods]
impl TeamsSend {
    fn send(slf: Py<Self>, py: Python<'_>, context: Object) -> Output {
        host::coroutine(py, async move {
            let activity = Python::attach(|py| slf.borrow(py).activity.clone_ref(py));
            let receipt = call(context, "send_activity", vec![activity], vec![]).await?;
            Python::attach(|py| {
                slf.borrow_mut(py).receipt = if receipt.bind(py).is_truthy()? {
                    receipt.bind(py).getattr("id")?.unbind()
                } else {
                    py.None()
                };
                Ok(py.None())
            })
        })
    }
}
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<Teams>()?;
    m.add("TeamsError", m.py().get_type::<TeamsError>())?;
    m.add_function(wrap_pyfunction!(load_teams, m)?)?;
    m.add_function(wrap_pyfunction!(teams_getattr, m)?)?;
    m.add_function(wrap_pyfunction!(teams_dir, m)?)?;
    m.add_function(wrap_pyfunction!(teams_normalize, m)?)?;
    m.add_function(wrap_pyfunction!(teams_text_payload, m)?)?;
    Ok(())
}
