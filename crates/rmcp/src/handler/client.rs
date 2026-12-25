// Sampling/Roots/Logging are SEP-2577-deprecated; internal references are expected.
#![expect(deprecated)]
pub mod progress;
use std::sync::Arc;

use crate::{
    error::ErrorData as McpError,
    model::*,
    service::{
        MaybeSendFuture, NotificationContext, RequestContext, RoleClient, Service, ServiceRole,
    },
};

impl<H: ClientHandler> Service<RoleClient> for H {
    async fn handle_request(
        &self,
        request: <RoleClient as ServiceRole>::PeerReq,
        context: RequestContext<RoleClient>,
    ) -> Result<<RoleClient as ServiceRole>::Resp, McpError> {
        match request {
            ServerRequest::PingRequest(_) => self.ping(context).await.map(ClientResult::empty),
            ServerRequest::CreateMessageRequest(request) => {
                // Spec 2025-11-25: `tools`/`toolChoice` without `sampling.tools` gets an error.
                if (request.params.tools.is_some() || request.params.tool_choice.is_some())
                    && self
                        .get_info()
                        .capabilities
                        .sampling
                        .and_then(|c| c.tools)
                        .is_none()
                {
                    return Err(McpError::invalid_params(
                        "client does not support sampling tools capability",
                        None,
                    ));
                }
                self.create_message(request.params, context)
                    .await
                    .map(Box::new)
                    .map(ClientResult::CreateMessageResult)
            }
            ServerRequest::ListRootsRequest(_) => self
                .list_roots(context)
                .await
                .map(ClientResult::ListRootsResult),
            ServerRequest::ElicitRequest(request) => {
                // Spec 2025-11-25: a mode the client did not declare gets -32602.
                let declared = self.get_info().capabilities.elicitation;
                let (supported, mode) = match &request.params {
                    ElicitRequestParams::FormElicitationParams { .. } => {
                        (declared.is_some_and(|c| c.supports_form()), "form")
                    }
                    ElicitRequestParams::UrlElicitationParams { .. } => {
                        (declared.is_some_and(|c| c.supports_url()), "url")
                    }
                };
                if !supported {
                    return Err(McpError::invalid_params(
                        format!("client does not support elicitation mode \"{mode}\""),
                        None,
                    ));
                }
                self.create_elicitation(request.params, context)
                    .await
                    .map(ClientResult::ElicitResult)
            }
            ServerRequest::CustomRequest(request) => self
                .on_custom_request(request, context)
                .await
                .map(ClientResult::CustomResult),
        }
    }

    async fn handle_notification(
        &self,
        notification: <RoleClient as ServiceRole>::PeerNot,
        context: NotificationContext<RoleClient>,
    ) -> Result<(), McpError> {
        match notification {
            ServerNotification::CancelledNotification(notification) => {
                self.on_cancelled(notification.params, context).await
            }
            ServerNotification::ProgressNotification(notification) => {
                self.on_progress(notification.params, context).await
            }
            ServerNotification::LoggingMessageNotification(notification) => {
                self.on_logging_message(notification.params, context).await
            }
            ServerNotification::ResourceUpdatedNotification(notification) => {
                self.on_resource_updated(notification.params, context).await
            }
            ServerNotification::ResourceListChangedNotification(_notification_no_param) => {
                self.on_resource_list_changed(context).await
            }
            ServerNotification::ToolListChangedNotification(_notification_no_param) => {
                self.on_tool_list_changed(context).await
            }
            ServerNotification::PromptListChangedNotification(_notification_no_param) => {
                self.on_prompt_list_changed(context).await
            }
            ServerNotification::SubscriptionsAcknowledgedNotification(notification) => {
                self.on_subscriptions_acknowledged(notification.params, context)
                    .await
            }
            ServerNotification::TaskStatusNotification(notification) => {
                self.on_task_status(notification.params, context).await
            }
            ServerNotification::CustomNotification(notification) => {
                self.on_custom_notification(notification, context).await
            }
        };
        Ok(())
    }

    fn get_info(&self) -> <RoleClient as ServiceRole>::Info {
        self.get_info()
    }
}

macro_rules! client_handler_methods {
    () => {
        fn ping(
            &self,
            context: RequestContext<RoleClient>,
        ) -> impl Future<Output = Result<(), McpError>> + MaybeSendFuture + '_ {
            std::future::ready(Ok(()))
        }

        fn create_message(
            &self,
            params: CreateMessageRequestParams,
            context: RequestContext<RoleClient>,
        ) -> impl Future<Output = Result<CreateMessageResult, McpError>> + MaybeSendFuture + '_ {
            std::future::ready(Err(
                McpError::method_not_found::<CreateMessageRequestMethod>(),
            ))
        }

        fn list_roots(
            &self,
            context: RequestContext<RoleClient>,
        ) -> impl Future<Output = Result<ListRootsResult, McpError>> + MaybeSendFuture + '_ {
            std::future::ready(Ok(ListRootsResult::default()))
        }

        /// Handle an elicitation request from a server asking for user input.
        ///
        /// This method is called when a server needs interactive input from the user
        /// during tool execution. Implementations should present the message to the user,
        /// collect their input according to the requested schema, and return the result.
        ///
        /// # Arguments
        /// * `request` - The elicitation request with message and schema
        /// * `context` - The request context
        ///
        /// # Returns
        /// The user's response including action (accept/decline/cancel) and optional data
        ///
        /// Requests for a mode not declared in [`ClientCapabilities::elicitation`]
        /// (from `get_info()`) are rejected with `-32602` before this method is called.
        /// For MRTR `inputRequests` this fails the whole round: the call returns the
        /// `-32602` error, and the other input responses of that round are not sent.
        ///
        /// # Default Behavior
        /// The default `get_info()` declares no elicitation modes, so requests are rejected
        /// with `-32602` before reaching this method. If the modes are declared but this
        /// method is not overridden, it declines every request.
        /// Real clients should declare their modes and override this to provide user interaction.
        ///
        /// # Example
        /// ```rust,no_run
        /// use rmcp::{
        ///     ClientHandler,
        ///     model::{
        ///         ClientConfig, ElicitRequestParams, ElicitResult, ElicitationAction,
        ///         ElicitationCapability, ElicitationSchema, ErrorData as McpError,
        ///         FormElicitationCapability, UrlElicitationCapability,
        ///     },
        ///     service::{RequestContext, RoleClient},
        /// };
        ///
        /// # struct MyClient;
        /// #
        /// # async fn get_user_input(
        /// #     _message: String,
        /// #     _schema: ElicitationSchema,
        /// # ) -> Result<serde_json::Value, McpError> {
        /// #     std::future::pending().await
        /// # }
        /// #
        /// # async fn open_url_in_browser(_url: String) -> Result<(), McpError> {
        /// #     Ok(())
        /// # }
        /// #
        /// impl ClientHandler for MyClient {
        ///     fn get_info(&self) -> ClientConfig {
        ///         let mut info = ClientConfig::default();
        ///         info.capabilities.elicitation = Some(
        ///             ElicitationCapability::new()
        ///                 .with_form(FormElicitationCapability::new())
        ///                 .with_url(UrlElicitationCapability::new()),
        ///         );
        ///         info
        ///     }
        ///
        ///     async fn create_elicitation(
        ///         &self,
        ///         request: ElicitRequestParams,
        ///         _context: RequestContext<RoleClient>,
        ///     ) -> Result<ElicitResult, McpError> {
        ///         match request {
        ///             ElicitRequestParams::FormElicitationParams {
        ///                 message,
        ///                 requested_schema,
        ///                 ..
        ///             } => {
        ///                 let input = get_user_input(message, requested_schema).await?;
        ///                 Ok(ElicitResult::new(ElicitationAction::Accept).with_content(input))
        ///             }
        ///             ElicitRequestParams::UrlElicitationParams { url, .. } => {
        ///                 open_url_in_browser(url).await?;
        ///                 Ok(ElicitResult::new(ElicitationAction::Accept))
        ///             }
        ///             _ => Ok(ElicitResult::new(ElicitationAction::Decline)),
        ///         }
        ///     }
        /// }
        /// ```
        fn create_elicitation(
            &self,
            request: ElicitRequestParams,
            context: RequestContext<RoleClient>,
        ) -> impl Future<Output = Result<ElicitResult, McpError>> + MaybeSendFuture + '_ {
            // Default implementation declines all requests - real clients should override this
            let _ = (request, context);
            std::future::ready(Ok(ElicitResult {
                action: ElicitationAction::Decline,
                content: None,
                meta: None,
            }))
        }

        fn on_custom_request(
            &self,
            request: CustomRequest,
            context: RequestContext<RoleClient>,
        ) -> impl Future<Output = Result<CustomResult, McpError>> + MaybeSendFuture + '_ {
            let CustomRequest { method, .. } = request;
            let _ = context;
            std::future::ready(Err(McpError::new(
                ErrorCode::METHOD_NOT_FOUND,
                method,
                None,
            )))
        }

        fn on_cancelled(
            &self,
            params: CancelledNotificationParam,
            context: NotificationContext<RoleClient>,
        ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
            std::future::ready(())
        }
        fn on_progress(
            &self,
            params: ProgressNotificationParam,
            context: NotificationContext<RoleClient>,
        ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
            std::future::ready(())
        }
        fn on_logging_message(
            &self,
            params: LoggingMessageNotificationParam,
            context: NotificationContext<RoleClient>,
        ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
            std::future::ready(())
        }
        fn on_resource_updated(
            &self,
            params: ResourceUpdatedNotificationParam,
            context: NotificationContext<RoleClient>,
        ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
            std::future::ready(())
        }
        /// Called for a `notifications/resources/list_changed` notification that
        /// is not routed to a [`Subscription`](crate::service::Subscription).
        ///
        /// See [`Self::on_tool_list_changed`]: on a `2026-07-28` connection,
        /// request it with [`Peer::listen`](crate::service::Peer::listen) and
        /// [`SubscriptionFilterBuilder::resources_list_changed`](crate::model::SubscriptionFilterBuilder::resources_list_changed).
        /// Notifications routed to that subscription are not delivered here. The
        /// cached resource list is invalidated on either path.
        fn on_resource_list_changed(
            &self,
            context: NotificationContext<RoleClient>,
        ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
            std::future::ready(())
        }
        /// Called for a `notifications/tools/list_changed` notification that is
        /// not routed to a [`Subscription`](crate::service::Subscription).
        ///
        /// On a `2026-07-28` connection, a server sends list-changed
        /// notifications on a listen stream that requested them. Open one with
        /// [`Peer::listen`](crate::service::Peer::listen) and a filter built with
        /// [`SubscriptionFilterBuilder::tools_list_changed`](crate::model::SubscriptionFilterBuilder::tools_list_changed),
        /// then read the notifications from the returned subscription.
        /// Notifications routed to a subscription are not delivered to this
        /// callback, so it mainly sees notifications without a matching
        /// subscription: from servers on earlier protocol versions, or from
        /// servers that send them unscoped.
        ///
        /// The client's cached `tools/list` response is invalidated on either
        /// path. See `examples/clients/src/subscriptions_streamhttp.rs`.
        fn on_tool_list_changed(
            &self,
            context: NotificationContext<RoleClient>,
        ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
            std::future::ready(())
        }
        /// Called for a `notifications/prompts/list_changed` notification that is
        /// not routed to a [`Subscription`](crate::service::Subscription).
        ///
        /// See [`Self::on_tool_list_changed`]: on a `2026-07-28` connection,
        /// request it with [`Peer::listen`](crate::service::Peer::listen) and
        /// [`SubscriptionFilterBuilder::prompts_list_changed`](crate::model::SubscriptionFilterBuilder::prompts_list_changed).
        /// Notifications routed to that subscription are not delivered here. The
        /// cached prompt list is invalidated on either path.
        fn on_prompt_list_changed(
            &self,
            context: NotificationContext<RoleClient>,
        ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
            std::future::ready(())
        }
        fn on_subscriptions_acknowledged(
            &self,
            params: SubscriptionsAcknowledgedNotificationParams,
            context: NotificationContext<RoleClient>,
        ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
            std::future::ready(())
        }

        fn on_task_status(
            &self,
            params: TaskStatusNotificationParams,
            context: NotificationContext<RoleClient>,
        ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
            std::future::ready(())
        }
        fn on_custom_notification(
            &self,
            notification: CustomNotification,
            context: NotificationContext<RoleClient>,
        ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
            let _ = (notification, context);
            std::future::ready(())
        }

        fn get_info(&self) -> ClientConfig {
            ClientConfig::default()
        }
    };
}

#[allow(unused_variables)]
#[cfg(not(feature = "local"))]
pub trait ClientHandler: Sized + Send + Sync + 'static {
    client_handler_methods!();
}

#[allow(unused_variables)]
#[cfg(feature = "local")]
pub trait ClientHandler: Sized + 'static {
    client_handler_methods!();
}

/// Do nothing, with the default client config.
impl ClientHandler for () {}

/// Do nothing, with a specific client config.
impl ClientHandler for ClientConfig {
    fn get_info(&self) -> ClientConfig {
        self.clone()
    }
}

macro_rules! impl_client_handler_for_wrapper {
    ($wrapper:ident) => {
        impl<T: ClientHandler> ClientHandler for $wrapper<T> {
            fn ping(
                &self,
                context: RequestContext<RoleClient>,
            ) -> impl Future<Output = Result<(), McpError>> + MaybeSendFuture + '_ {
                (**self).ping(context)
            }

            fn create_message(
                &self,
                params: CreateMessageRequestParams,
                context: RequestContext<RoleClient>,
            ) -> impl Future<Output = Result<CreateMessageResult, McpError>> + MaybeSendFuture + '_
            {
                (**self).create_message(params, context)
            }

            fn list_roots(
                &self,
                context: RequestContext<RoleClient>,
            ) -> impl Future<Output = Result<ListRootsResult, McpError>> + MaybeSendFuture + '_
            {
                (**self).list_roots(context)
            }

            fn create_elicitation(
                &self,
                request: ElicitRequestParams,
                context: RequestContext<RoleClient>,
            ) -> impl Future<Output = Result<ElicitResult, McpError>> + MaybeSendFuture + '_ {
                (**self).create_elicitation(request, context)
            }

            fn on_custom_request(
                &self,
                request: CustomRequest,
                context: RequestContext<RoleClient>,
            ) -> impl Future<Output = Result<CustomResult, McpError>> + MaybeSendFuture + '_ {
                (**self).on_custom_request(request, context)
            }

            fn on_cancelled(
                &self,
                params: CancelledNotificationParam,
                context: NotificationContext<RoleClient>,
            ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
                (**self).on_cancelled(params, context)
            }

            fn on_progress(
                &self,
                params: ProgressNotificationParam,
                context: NotificationContext<RoleClient>,
            ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
                (**self).on_progress(params, context)
            }

            fn on_logging_message(
                &self,
                params: LoggingMessageNotificationParam,
                context: NotificationContext<RoleClient>,
            ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
                (**self).on_logging_message(params, context)
            }

            fn on_resource_updated(
                &self,
                params: ResourceUpdatedNotificationParam,
                context: NotificationContext<RoleClient>,
            ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
                (**self).on_resource_updated(params, context)
            }

            fn on_resource_list_changed(
                &self,
                context: NotificationContext<RoleClient>,
            ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
                (**self).on_resource_list_changed(context)
            }

            fn on_tool_list_changed(
                &self,
                context: NotificationContext<RoleClient>,
            ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
                (**self).on_tool_list_changed(context)
            }

            fn on_prompt_list_changed(
                &self,
                context: NotificationContext<RoleClient>,
            ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
                (**self).on_prompt_list_changed(context)
            }

            fn on_subscriptions_acknowledged(
                &self,
                params: SubscriptionsAcknowledgedNotificationParams,
                context: NotificationContext<RoleClient>,
            ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
                (**self).on_subscriptions_acknowledged(params, context)
            }

            fn on_task_status(
                &self,
                params: TaskStatusNotificationParams,
                context: NotificationContext<RoleClient>,
            ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
                (**self).on_task_status(params, context)
            }

            fn on_custom_notification(
                &self,
                notification: CustomNotification,
                context: NotificationContext<RoleClient>,
            ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
                (**self).on_custom_notification(notification, context)
            }

            fn get_info(&self) -> ClientConfig {
                (**self).get_info()
            }
        }
    };
}

impl_client_handler_for_wrapper!(Box);
impl_client_handler_for_wrapper!(Arc);
