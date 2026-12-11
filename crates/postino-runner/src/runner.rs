//! [`Runner`], the request execution pipeline (see `docs/architecture.md`): build the variable
//! scope, run the pre script, interpolate, send the request, run the post script, and collect a
//! complete [`RunResult`] for the UI.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use postino_core::{
    ApiKeyLocation, Auth, CollectionSettings, Environment, KeyValue, OAUTH_TOKEN_FUNCTION,
    OAuthProfile, Request, ResolvedRequest, Response, TokenPlacement, VarScope, oauth_token_calls,
    oauth_token_variable,
};
use postino_http::{Client, HttpError, SendOptions};
use postino_oauth::{
    Force, MemoryStore, NoSignIn, OAuthEnv, OAuthError, OAuthRun, SignInHandler, TokenStore,
    ensure_token, token_key,
};
use postino_script::{PostContext, PreContext, ScriptEngine};

use crate::inherit::{effective_auth, effective_request, merge_vars};
use crate::resolve::{MultipartFiles, resolve};
use crate::result::{FailedStage, RunResult};
use crate::script_bridge::{
    apply_script_request, apply_script_response, resolved_to_script_request, to_script_request,
    to_script_response,
};
use crate::session_env::SessionEnv;

/// Runs a [`Request`] end to end: pre script, interpolation, send, post script.
///
/// A `Runner` is cheap to keep around: it only holds the [`ScriptEngine`] implementation and the
/// [`SendOptions`] every request is sent with. Create one per application (or one per test) and
/// call [`Runner::run`] for every request.
pub struct Runner {
    engine: Arc<dyn ScriptEngine>,
    options: SendOptions,
    /// Where the relative paths of multipart files start: the workspace.
    base_dir: Option<PathBuf>,
    /// The workspace's OAuth 2.0 profiles and where their tokens live.
    oauth: OAuthConfig,
}

/// What [`Runner`] needs to send a request whose auth is an OAuth 2.0 profile (#225).
#[derive(Clone)]
pub struct OAuthConfig {
    /// The workspace id of the token keys, see [`postino_oauth::workspace_id`].
    pub workspace: String,
    /// The profiles of the workspace's `project.toml`.
    pub profiles: Arc<Vec<OAuthProfile>>,
    /// Where tokens are kept.
    pub store: Arc<dyn TokenStore>,
    /// The browser sign-in of the authorization code grant.
    pub sign_in: Arc<dyn SignInHandler>,
}

impl Default for OAuthConfig {
    /// No profiles, tokens in memory, no browser sign-in.
    fn default() -> Self {
        OAuthConfig {
            workspace: String::new(),
            profiles: Arc::new(Vec::new()),
            store: Arc::new(MemoryStore::default()),
            sign_in: Arc::new(NoSignIn),
        }
    }
}

impl OAuthConfig {
    /// The profile named `name`.
    pub fn profile(&self, name: &str) -> Option<&OAuthProfile> {
        self.profiles.iter().find(|profile| profile.name == name)
    }

    /// `request` with its OAuth 2.0 auth replaced by the header or query entry its profile sends
    /// the token in, for the code snippet (#269): the token kept for `environment` when it is
    /// still valid, [`SNIPPET_TOKEN_PLACEHOLDER`] otherwise. Never asks for a token. Any other
    /// auth, or an unknown profile, leaves `request` as it is.
    #[must_use]
    pub fn with_snippet_token(&self, request: &Request, environment: &str) -> Request {
        self.with_snippet_token_with_collections(request, &[], environment)
    }

    /// [`Self::with_snippet_token`], resolving [`Auth::Inherit`] through `collections` (ordered
    /// outermost to innermost) first so an inherited OAuth 2.0 profile also renders its token or
    /// [`SNIPPET_TOKEN_PLACEHOLDER`].
    #[must_use]
    pub fn with_snippet_token_with_collections(
        &self,
        request: &Request,
        collections: &[CollectionSettings],
        environment: &str,
    ) -> Request {
        let resolved_auth = effective_auth(collections, &request.auth);
        let Auth::OAuth2 { profile, scope } = &resolved_auth else {
            return request.clone();
        };
        let Some(profile) = self.profile(profile) else {
            return request.clone();
        };
        let key = token_key(&self.workspace, environment, profile, scope);
        let token = self
            .store
            .get(&key)
            .filter(|token| token.is_valid_at(SystemTime::now()))
            .map_or_else(
                || SNIPPET_TOKEN_PLACEHOLDER.to_string(),
                |token| token.access_token,
            );
        let mut request = request.clone();
        request.auth = token_auth(profile, &token);
        request
    }
}

/// What a code snippet shows in place of an OAuth 2.0 token Postino does not hold, see
/// [`OAuthConfig::with_snippet_token`].
pub const SNIPPET_TOKEN_PLACEHOLDER: &str = "<access token>";

/// The auth that carries `token` the way `profile` sends it, so the usual rules apply (an
/// enabled header or query entry of the same name wins).
fn token_auth(profile: &OAuthProfile, token: &str) -> Auth {
    match profile.token_placement {
        TokenPlacement::Header => Auth::ApiKey {
            name: "Authorization".to_string(),
            value: if profile.token_prefix.trim().is_empty() {
                token.to_string()
            } else {
                format!("{} {token}", profile.token_prefix.trim())
            },
            location: ApiKeyLocation::Header,
        },
        TokenPlacement::Query => Auth::ApiKey {
            name: profile.token_param.clone(),
            value: token.to_string(),
            location: ApiKeyLocation::Query,
        },
    }
}

impl Runner {
    /// Creates a runner that uses `engine` for `::: pre`/`::: post` scripts and sends requests
    /// with `options`.
    #[must_use]
    pub fn new(engine: Arc<dyn ScriptEngine>, options: SendOptions) -> Self {
        Self {
            engine,
            options,
            base_dir: None,
            oauth: OAuthConfig::default(),
        }
    }

    /// Gives the runner the workspace's OAuth 2.0 profiles and token store.
    #[must_use]
    pub fn with_oauth(mut self, oauth: OAuthConfig) -> Self {
        self.oauth = oauth;
        self
    }

    /// Gets, once, the token of every profile `requests` use (their `oauth2` auth and their
    /// `oauthToken()` calls), so the sends that follow find it stored: a load test calls this
    /// before its virtual users start. Returns what each profile did; a failure is reported
    /// again, as `FailedStage::Auth`, by every send that needs it.
    pub fn prepare_oauth(
        &self,
        requests: &[&Request],
        environment: &Environment,
        session_env: &SessionEnv,
    ) -> Vec<OAuthRun> {
        let pairs: Vec<(&Request, &[CollectionSettings])> =
            requests.iter().map(|&req| (req, &[][..])).collect();
        self.prepare_oauth_with_collections(&pairs, environment, session_env)
    }

    /// [`Self::prepare_oauth`], resolving each request's effective auth, headers, and variables
    /// through its enclosing `collections` (ordered outermost to innermost).
    pub fn prepare_oauth_with_collections(
        &self,
        requests: &[(&Request, &[CollectionSettings])],
        environment: &Environment,
        session_env: &SessionEnv,
    ) -> Vec<OAuthRun> {
        let mut wanted: Vec<(String, String, Vec<KeyValue>)> = Vec::new();
        for (request, collections) in requests {
            let effective = effective_request(request, collections);
            let collection_vars = merge_vars(collections);
            let vars = VarScope {
                request_vars: &[],
                session_env: session_env.as_slice(),
                collection_vars: &collection_vars,
                environment: &environment.variables,
            };
            if let Auth::OAuth2 { profile, scope } = &effective.auth {
                wanted.push((profile.clone(), scope.clone(), collection_vars.clone()));
            }
            for profile in oauth_token_profiles(&effective, &vars) {
                wanted.push((profile, String::new(), collection_vars.clone()));
            }
        }
        let mut runs = Vec::new();
        let mut seen = Vec::new();
        for (profile, scope, collection_vars) in wanted {
            if seen.contains(&(profile.clone(), scope.clone())) {
                continue;
            }
            seen.push((profile.clone(), scope.clone()));
            runs.push(self.oauth_token_with_vars(
                &profile,
                &scope,
                environment,
                session_env,
                &collection_vars,
                Force::None,
            ));
        }
        runs
    }

    /// Gets the token of the profile `name` for `environment`, as Send does, or with `force` as
    /// the buttons of the Auth tab do. `scope` overrides the profile's when not empty.
    pub fn oauth_token(
        &self,
        name: &str,
        scope: &str,
        environment: &Environment,
        session_env: &SessionEnv,
        force: Force,
    ) -> OAuthRun {
        self.oauth_token_with_vars(name, scope, environment, session_env, &[], force)
    }

    /// [`Self::oauth_token`], including `collection_vars` when interpolating profile fields.
    fn oauth_token_with_vars(
        &self,
        name: &str,
        scope: &str,
        environment: &Environment,
        session_env: &SessionEnv,
        collection_vars: &[KeyValue],
        force: Force,
    ) -> OAuthRun {
        let vars = VarScope {
            request_vars: &[],
            session_env: session_env.as_slice(),
            collection_vars,
            environment: &environment.variables,
        };
        match self.oauth.profile(name) {
            Some(profile) => {
                let env = OAuthEnv {
                    workspace: &self.oauth.workspace,
                    environment: &environment.name,
                    store: self.oauth.store.as_ref(),
                    options: &self.options,
                    sign_in: self.oauth.sign_in.as_ref(),
                };
                ensure_token(&env, profile, scope, &vars, force)
            }
            None => {
                let missing = OAuthProfile::new(name, Default::default());
                OAuthRun {
                    profile: name.to_string(),
                    environment: environment.name.clone(),
                    key: token_key(&self.oauth.workspace, &environment.name, &missing, scope),
                    steps: Vec::new(),
                    event: None,
                    result: Err(OAuthError::UnknownProfile(name.to_string())),
                }
            }
        }
    }

    /// Makes the relative paths of multipart files start at `base_dir`, the workspace folder.
    #[must_use]
    pub fn with_base_dir(mut self, base_dir: Option<PathBuf>) -> Self {
        self.base_dir = base_dir;
        self
    }

    /// Runs `request` against `environment`, applying any environment changes the scripts make
    /// to `session_env`. The request is sent on a new connection, closed afterwards.
    ///
    /// This never fails: every kind of failure (a pre script exception, a send error, a post
    /// script exception) is reported inside the returned [`RunResult`] instead of a top-level
    /// `Result` (see [`RunResult::failed_stage`]), alongside whatever was collected before the
    /// failure.
    pub fn run(
        &self,
        request: &Request,
        environment: &Environment,
        session_env: &mut SessionEnv,
    ) -> RunResult {
        self.run_with_collections(request, &[], environment, session_env)
    }

    /// [`Self::run`], applying `collections` (ordered outermost to innermost): merged headers,
    /// collection variables, effective auth, and chained pre/post scripts.
    pub fn run_with_collections(
        &self,
        request: &Request,
        collections: &[CollectionSettings],
        environment: &Environment,
        session_env: &mut SessionEnv,
    ) -> RunResult {
        self.execute(request, collections, environment, session_env, |resolved| {
            postino_http::send(resolved, &self.options)
        })
    }

    /// A [`Client`] that sends with this runner's options, for [`Self::run_with`].
    #[must_use]
    pub fn client(&self) -> Client {
        Client::new(self.options.clone())
    }

    /// [`Self::run`], sending the request through `client`, which reuses its open connections
    /// (keep-alive). `client` should come from [`Self::client`], so it has the same options.
    pub fn run_with(
        &self,
        request: &Request,
        environment: &Environment,
        session_env: &mut SessionEnv,
        client: &Client,
    ) -> RunResult {
        self.run_with_client_and_collections(request, &[], environment, session_env, client)
    }

    /// [`Self::run_with`], applying `collections` (ordered outermost to innermost).
    pub fn run_with_client_and_collections(
        &self,
        request: &Request,
        collections: &[CollectionSettings],
        environment: &Environment,
        session_env: &mut SessionEnv,
        client: &Client,
    ) -> RunResult {
        self.execute(request, collections, environment, session_env, |resolved| {
            client.send(resolved)
        })
    }

    /// [`Self::run`], with `send` doing the sending instead of this runner's client: the
    /// command line streams a download to a file this way. `send` must use this runner's
    /// options, see [`Self::client`].
    pub fn run_sending(
        &self,
        request: &Request,
        environment: &Environment,
        session_env: &mut SessionEnv,
        send: impl FnOnce(&ResolvedRequest) -> Result<Response, HttpError>,
    ) -> RunResult {
        self.execute(request, &[], environment, session_env, send)
    }

    /// The pipeline behind [`Self::run`] and [`Self::run_with`], which only differ in `send`.
    fn execute(
        &self,
        request: &Request,
        collections: &[CollectionSettings],
        environment: &Environment,
        session_env: &mut SessionEnv,
        send: impl FnOnce(&ResolvedRequest) -> Result<Response, HttpError>,
    ) -> RunResult {
        let started_at = SystemTime::now();
        let mut console = Vec::new();
        let mut tests = Vec::new();
        let mut persisted_env_changes = Vec::new();

        let collection_vars = merge_vars(collections);
        let mut working_request = effective_request(request, collections);

        // 0. The OAuth 2.0 token, before the pre script: scripts have no network, and the token
        // only depends on the environment and collection variables.
        let mut token_auth_value = None;
        let mut oauth: Option<OAuthRun> = None;
        if let Auth::OAuth2 { profile, scope } = &working_request.auth {
            let run = self.oauth_token_with_vars(
                profile,
                scope,
                environment,
                session_env,
                &collection_vars,
                Force::None,
            );
            match (&run.result, self.oauth.profile(profile)) {
                (Ok(token), Some(profile)) => {
                    token_auth_value = Some(token_auth(profile, &token.access_token));
                    oauth = Some(run);
                }
                _ => {
                    return RunResult {
                        resolved_request: None,
                        response: None,
                        tests,
                        console,
                        warnings: Vec::new(),
                        failed_stage: Some(FailedStage::Auth),
                        started_at,
                        sent_at: None,
                        finished_at: SystemTime::now(),
                        oauth: Some(run),
                        oauth_more: Vec::new(),
                        persisted_env_changes: Vec::new(),
                    };
                }
            }
        }

        // The tokens `oauthToken()` calls ask for, for the request variables.
        let mut oauth_more: Vec<OAuthRun> = Vec::new();
        let mut token_vars: Vec<KeyValue> = Vec::new();
        if let Some(run) = &oauth
            && let Ok(token) = &run.result
        {
            push_token_vars(&mut token_vars, &run.profile, token);
        }
        let calls = {
            let vars = VarScope {
                request_vars: &[],
                session_env: session_env.as_slice(),
                collection_vars: &collection_vars,
                environment: &environment.variables,
            };
            oauth_token_profiles(&working_request, &vars)
        };
        for name in calls {
            let already = oauth
                .iter()
                .chain(oauth_more.iter())
                .any(|run| run.profile == name && run.key.scope.is_none());
            if already {
                continue;
            }
            let run = self.oauth_token_with_vars(
                &name,
                "",
                environment,
                session_env,
                &collection_vars,
                Force::None,
            );
            match &run.result {
                Ok(token) => {
                    push_token_vars(&mut token_vars, &name, token);
                    if oauth.is_none() {
                        oauth = Some(run);
                    } else {
                        oauth_more.push(run);
                    }
                }
                Err(_) => {
                    if let Some(first) = oauth.take() {
                        oauth_more.insert(0, first);
                    }
                    return RunResult {
                        resolved_request: None,
                        response: None,
                        tests,
                        console,
                        warnings: Vec::new(),
                        failed_stage: Some(FailedStage::Auth),
                        started_at,
                        sent_at: None,
                        finished_at: SystemTime::now(),
                        oauth: Some(run),
                        oauth_more,
                        persisted_env_changes: Vec::new(),
                    };
                }
            }
        }

        // 1. Pre scripts (outermost collection -> innermost collection -> request), skipping empty.
        let mut request_vars: Vec<KeyValue> = Vec::new();
        for script in collections
            .iter()
            .map(|collection| collection.pre_script.as_str())
            .chain(std::iter::once(request.pre_script.as_str()))
            .filter(|script| !script.trim().is_empty())
        {
            let ctx = PreContext {
                request: to_script_request(&working_request),
                vars: request_vars.clone(),
                env: session_env.merged_with_collections(environment, &collection_vars),
            };
            let started = Instant::now();
            let outcome = self.engine.run_pre(script, ctx);
            log::trace!(
                "pre-request script ran in {} us",
                started.elapsed().as_micros()
            );
            match outcome {
                Err(error) => {
                    // An uncaught exception in any pre script aborts the run: nothing is sent.
                    return RunResult {
                        resolved_request: None,
                        response: None,
                        tests,
                        console,
                        warnings: Vec::new(),
                        failed_stage: Some(FailedStage::Pre(error)),
                        started_at,
                        sent_at: None,
                        finished_at: SystemTime::now(),
                        oauth,
                        oauth_more,
                        persisted_env_changes,
                    };
                }
                Ok(outcome) => {
                    working_request = apply_script_request(&working_request, outcome.request);
                    request_vars = outcome.vars;
                    session_env.apply(&outcome.env_changes);
                    persisted_env_changes.extend(
                        outcome
                            .env_changes
                            .into_iter()
                            .filter(|change| change.scope().is_persisted()),
                    );
                    console.extend(outcome.console);
                    tests.extend(outcome.tests);
                }
            }
        }

        if let Some(auth) = token_auth_value {
            working_request.auth = auth;
        }
        request_vars.extend(token_vars);

        // 2. Interpolate into a ResolvedRequest. Never fatal: unresolved markers become warnings.
        let scope = VarScope {
            request_vars: &request_vars,
            session_env: session_env.as_slice(),
            collection_vars: &collection_vars,
            environment: &environment.variables,
        };
        let started = Instant::now();
        let (resolved, warnings, file_error) = resolve(
            &working_request,
            &scope,
            MultipartFiles::Read(self.base_dir.as_deref()),
        );
        log::trace!(
            "interpolated in {} us, {} warnings",
            started.elapsed().as_micros(),
            warnings.len()
        );

        // 3. Send.
        let sent_at = SystemTime::now();
        let sent = match file_error {
            Some(error) => Err(HttpError::InvalidRequest(error)),
            None => send(&resolved),
        };
        let mut response = match sent {
            Ok(response) => response,
            Err(error) => {
                return RunResult {
                    resolved_request: Some(resolved),
                    response: None,
                    tests,
                    console,
                    warnings,
                    failed_stage: Some(FailedStage::Send(error)),
                    started_at,
                    sent_at: Some(sent_at),
                    finished_at: SystemTime::now(),
                    oauth,
                    oauth_more,
                    persisted_env_changes,
                };
            }
        };

        // 4. Post scripts (outermost collection -> innermost collection -> request), skipping empty.
        for script in collections
            .iter()
            .map(|collection| collection.post_script.as_str())
            .chain(std::iter::once(request.post_script.as_str()))
            .filter(|script| !script.trim().is_empty())
        {
            let ctx = PostContext {
                request: resolved_to_script_request(&resolved),
                response: to_script_response(&response),
                vars: request_vars.clone(),
                env: session_env.merged_with_collections(environment, &collection_vars),
            };
            let started = Instant::now();
            let outcome = self.engine.run_post(script, ctx);
            log::trace!(
                "post-response script ran in {} us",
                started.elapsed().as_micros()
            );
            match outcome {
                Err(error) => {
                    // An engine-level failure (timeout, memory limit, ...): unlike a plain
                    // script exception, there is no PostOutcome to read console lines or tests
                    // from.
                    return RunResult {
                        resolved_request: Some(resolved),
                        response: Some(response),
                        tests,
                        console,
                        warnings,
                        failed_stage: Some(FailedStage::Post(error)),
                        started_at,
                        sent_at: Some(sent_at),
                        finished_at: SystemTime::now(),
                        oauth,
                        oauth_more,
                        persisted_env_changes,
                    };
                }
                Ok(outcome) => {
                    apply_script_response(&mut response, outcome.response);
                    request_vars = outcome.vars;
                    session_env.apply(&outcome.env_changes);
                    persisted_env_changes.extend(
                        outcome
                            .env_changes
                            .into_iter()
                            .filter(|change| change.scope().is_persisted()),
                    );
                    console.extend(outcome.console);
                    tests.extend(outcome.tests);
                    if let Some(script_error) = outcome.script_error {
                        // A plain uncaught exception: stop remaining post scripts, keep the
                        // response and whatever console/tests ran before it was thrown.
                        return RunResult {
                            resolved_request: Some(resolved),
                            response: Some(response),
                            tests,
                            console,
                            warnings,
                            failed_stage: Some(FailedStage::Post(script_error)),
                            started_at,
                            sent_at: Some(sent_at),
                            finished_at: SystemTime::now(),
                            oauth,
                            oauth_more,
                            persisted_env_changes,
                        };
                    }
                }
            }
        }

        RunResult {
            resolved_request: Some(resolved),
            response: Some(response),
            tests,
            console,
            warnings,
            failed_stage: None,
            started_at,
            sent_at: Some(sent_at),
            finished_at: SystemTime::now(),
            oauth,
            oauth_more,
            persisted_env_changes,
        }
    }
}

/// Adds the variables `oauthToken("<profile>")` reads: the access token, and the id token when
/// there is one.
fn push_token_vars(vars: &mut Vec<KeyValue>, profile: &str, token: &postino_oauth::TokenSet) {
    vars.push(KeyValue::new(
        oauth_token_variable(profile, "access_token"),
        token.access_token.clone(),
    ));
    if let Some(id_token) = &token.id_token {
        vars.push(KeyValue::new(
            oauth_token_variable(profile, "id_token"),
            id_token.clone(),
        ));
    }
}

/// The profiles the `oauthToken()` calls of `request` name, in order, without repeats.
fn oauth_token_profiles(request: &Request, vars: &VarScope) -> Vec<String> {
    let mut texts: Vec<&str> = vec![request.url.as_str()];
    for entry in request
        .headers
        .iter()
        .chain(request.query.iter())
        .chain(request.path.iter())
    {
        if entry.enabled {
            texts.push(&entry.key);
            texts.push(&entry.value);
        }
    }
    match &request.auth {
        Auth::Basic { username, password } => texts.extend([username.as_str(), password.as_str()]),
        Auth::Bearer { token } => texts.push(token),
        Auth::ApiKey { name, value, .. } => texts.extend([name.as_str(), value.as_str()]),
        Auth::OAuth2 { .. } | Auth::None | Auth::Inherit => {}
    }
    match &request.body {
        postino_core::Body::Json(text)
        | postino_core::Body::Text(text)
        | postino_core::Body::Xml(text) => texts.push(text),
        postino_core::Body::Form(fields) | postino_core::Body::Multipart(fields) => {
            for field in fields.iter().filter(|field| field.enabled) {
                texts.push(&field.key);
                texts.push(&field.value);
            }
        }
        postino_core::Body::None => {}
    }
    let mut profiles: Vec<String> = Vec::new();
    for text in texts {
        if !text.contains(OAUTH_TOKEN_FUNCTION) {
            continue;
        }
        for (profile, _) in oauth_token_calls(text, vars) {
            if !profiles.contains(&profile) {
                profiles.push(profile);
            }
        }
    }
    profiles
}
