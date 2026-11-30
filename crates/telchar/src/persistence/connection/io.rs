use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::time::{Duration, Instant};

use tokio_postgres::{Client, Config, NoTls, Row, SimpleQueryMessage, ToStatement, types::ToSql};
use tokio_postgres_rustls::MakeRustlsConnect;

const CONNECTION_BUDGET: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub enum DatabaseError {
    Query(tokio_postgres::Error),
    Deadline,
    Cancelled,
    Closed,
    Runtime(std::io::Error),
}

impl DatabaseError {
    /// Bounded diagnostic class; never includes SQL, parameters or server messages.
    pub fn cause(&self) -> &'static str {
        match self {
            Self::Deadline => "deadline",
            Self::Cancelled => "cancelled",
            Self::Closed => "closed",
            Self::Runtime(_) => "runtime",
            Self::Query(error) if error.is_closed() => "closed",
            Self::Query(error) if error.as_db_error().is_some() => "server",
            Self::Query(_) => "transport-or-protocol",
        }
    }

    pub fn as_db_error(&self) -> Option<&tokio_postgres::error::DbError> {
        match self {
            Self::Query(error) => error.as_db_error(),
            _ => None,
        }
    }

    pub fn code(&self) -> Option<&tokio_postgres::error::SqlState> {
        self.as_db_error().map(|error| error.code())
    }
}

impl std::fmt::Display for DatabaseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Query(_) => "database query failed",
            Self::Deadline => {
                "database connection deadline exceeded; mutation outcome may be unknown"
            }
            Self::Cancelled => "database request cancelled; mutation outcome may be unknown",
            Self::Closed => "database connection closed",
            Self::Runtime(_) => "database runtime unavailable",
        })
    }
}

impl std::error::Error for DatabaseError {}

#[derive(Clone)]
pub(super) enum Security {
    Plain,
    Tls(MakeRustlsConnect),
}

pub(super) struct Manager {
    pub config: Config,
    pub security: Security,
}

impl r2d2::ManageConnection for Manager {
    type Connection = DatabaseClient;
    type Error = DatabaseError;

    fn connect(&self) -> Result<DatabaseClient, DatabaseError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(DatabaseError::Runtime)?;
        let deadline = Instant::now() + CONNECTION_BUDGET;
        let (client, connection): (_, ConnectionFuture) = runtime.block_on(async {
            let connect = async {
                match &self.security {
                    Security::Plain => {
                        let (client, connection) = self.config.connect(NoTls).await?;
                        Ok((client, Box::pin(connection) as ConnectionFuture))
                    }
                    Security::Tls(tls) => {
                        let (client, connection) = self.config.connect(tls.clone()).await?;
                        Ok((client, Box::pin(connection) as ConnectionFuture))
                    }
                }
            };
            tokio::time::timeout_at(deadline.into(), connect)
                .await
                .map_err(|_| DatabaseError::Deadline)?
                .map_err(DatabaseError::Query)
        })?;
        let cancellation = client.cancel_token();
        Ok(DatabaseClient {
            client,
            driver: Driver {
                runtime,
                cancellation,
                security: self.security.clone(),
                connection: Some(connection),
                deadline,
                request: None,
                ownership: None,
            },
        })
    }

    fn is_valid(&self, connection: &mut DatabaseClient) -> Result<(), DatabaseError> {
        connection.simple_query("").map(|_| ())
    }

    fn has_broken(&self, connection: &mut DatabaseClient) -> bool {
        connection.driver.connection.is_none() || connection.client.is_closed()
    }
}

type ConnectionFuture = Pin<Box<dyn Future<Output = Result<(), tokio_postgres::Error>> + Send>>;

struct Driver {
    runtime: tokio::runtime::Runtime,
    connection: Option<ConnectionFuture>,
    cancellation: tokio_postgres::CancelToken,
    security: Security,
    deadline: Instant,
    request: Option<super::RequestBudget>,
    ownership: Option<crate::service::singleton_ownership::OwnershipObserver>,
}

impl Driver {
    fn run<T>(
        &mut self,
        operation_name: &'static str,
        operation: impl Future<Output = Result<T, tokio_postgres::Error>>,
    ) -> Result<T, DatabaseError> {
        let started = Instant::now();
        let connection = self.connection.as_mut().ok_or(DatabaseError::Closed)?;
        let mut disconnected = false;
        let request = self.request.clone();
        let result = self.runtime.block_on(async {
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(self.deadline.into()) => Err(DatabaseError::Deadline),
                _ = async {
                    if let Some(request) = request {
                        loop {
                            if request.cancelled.load(std::sync::atomic::Ordering::Acquire) {
                                return;
                            }
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => Err(DatabaseError::Cancelled),
                result = connection => {
                    disconnected = true;
                    match result {
                        Ok(()) => Err(DatabaseError::Closed),
                        Err(error) => Err(DatabaseError::Query(error)),
                    }
                },
                result = operation => result.map_err(DatabaseError::Query),
            }
        });
        if matches!(
            result,
            Err(DatabaseError::Deadline | DatabaseError::Cancelled)
        ) {
            self.runtime.block_on(async {
                let cancel = async {
                    match &self.security {
                        Security::Plain => self.cancellation.cancel_query(NoTls).await,
                        Security::Tls(tls) => self.cancellation.cancel_query(tls.clone()).await,
                    }
                };
                let _ = tokio::time::timeout(Duration::from_millis(250), cancel).await;
            });
        }
        if let Err(error) = &result {
            tracing::warn!(
                event = "database.connection.operation_failed",
                operation = operation_name,
                cause = error.cause(),
                sqlstate = error.code().map(|code| code.code()).unwrap_or("none"),
                elapsed_ms = started.elapsed().as_millis() as u64,
                ownership_observed = self.ownership.is_some(),
                "database operation failed"
            );
            if let Some(owner) = &self.ownership {
                owner.observe_database_error(error);
            }
        }
        if disconnected
            || matches!(
                result,
                Err(DatabaseError::Deadline | DatabaseError::Cancelled | DatabaseError::Closed)
            )
            || self.client_closed_error(&result)
        {
            self.connection.take();
        }
        result
    }

    fn client_closed_error<T>(&self, result: &Result<T, DatabaseError>) -> bool {
        matches!(result, Err(DatabaseError::Query(error)) if error.is_closed())
    }
}

pub struct DatabaseClient {
    client: Client,
    driver: Driver,
}

impl DatabaseClient {
    pub(super) fn observe_ownership(
        &mut self,
        owner: Option<crate::service::singleton_ownership::OwnershipObserver>,
    ) {
        self.driver.ownership = owner;
    }

    pub(super) fn validate(
        &mut self,
        deadline: Instant,
        request: Option<super::RequestBudget>,
    ) -> Result<(), DatabaseError> {
        self.driver.deadline = deadline;
        self.driver.request = request;
        let result = self.simple_query("").map(|_| ());
        if result.is_err() {
            self.driver.connection.take();
        }
        result
    }

    pub fn query<T>(
        &mut self,
        statement: &T,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, DatabaseError>
    where
        T: ?Sized + ToStatement,
    {
        super::super::telemetry::run("query", || {
            self.driver
                .run("query", self.client.query(statement, parameters))
        })
    }

    /// Visits rows without retaining the result set, under the connection deadline.
    pub fn query_each<T>(
        &mut self,
        statement: &T,
        parameters: &[&(dyn ToSql + Sync)],
        mut visit: impl FnMut(Row),
    ) -> Result<(), DatabaseError>
    where
        T: ?Sized + ToStatement,
    {
        use tokio_stream::StreamExt;
        super::super::telemetry::run("query", || {
            self.driver.run("query", async {
                let rows = self
                    .client
                    .query_raw(statement, parameters.iter().copied())
                    .await?;
                tokio::pin!(rows);
                while let Some(row) = rows.next().await {
                    visit(row?);
                    tokio::task::yield_now().await;
                }
                Ok(())
            })
        })
    }

    pub fn query_one<T>(
        &mut self,
        statement: &T,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<Row, DatabaseError>
    where
        T: ?Sized + ToStatement,
    {
        super::super::telemetry::run("query_one", || {
            self.driver
                .run("query_one", self.client.query_one(statement, parameters))
        })
    }

    pub fn query_opt<T>(
        &mut self,
        statement: &T,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, DatabaseError>
    where
        T: ?Sized + ToStatement,
    {
        super::super::telemetry::run("query_opt", || {
            self.driver
                .run("query_opt", self.client.query_opt(statement, parameters))
        })
    }

    pub fn execute<T>(
        &mut self,
        statement: &T,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<u64, DatabaseError>
    where
        T: ?Sized + ToStatement,
    {
        super::super::telemetry::run("execute", || {
            self.driver
                .run("execute", self.client.execute(statement, parameters))
        })
    }

    pub fn batch_execute(&mut self, query: &str) -> Result<(), DatabaseError> {
        super::super::telemetry::run("batch_execute", || {
            self.driver
                .run("batch_execute", self.client.batch_execute(query))
        })
    }

    pub fn simple_query(&mut self, query: &str) -> Result<Vec<SimpleQueryMessage>, DatabaseError> {
        super::super::telemetry::run("simple_query", || {
            self.driver
                .run("simple_query", self.client.simple_query(query))
        })
    }

    pub fn transaction(&mut self) -> Result<DatabaseTransaction<'_>, DatabaseError> {
        self.batch_execute("BEGIN")?;
        Ok(DatabaseTransaction {
            client: self,
            done: false,
        })
    }
}

pub struct DatabaseTransaction<'a> {
    client: &'a mut DatabaseClient,
    done: bool,
}

impl DatabaseTransaction<'_> {
    pub fn commit(mut self) -> Result<(), DatabaseError> {
        self.done = true;
        let result = self.client.batch_execute("COMMIT");
        if result.is_err() {
            self.client.driver.connection.take();
        }
        result
    }

    pub fn rollback(mut self) -> Result<(), DatabaseError> {
        self.done = true;
        let result = self.client.batch_execute("ROLLBACK");
        if result.is_err() {
            self.client.driver.connection.take();
        }
        result
    }
}

impl Drop for DatabaseTransaction<'_> {
    fn drop(&mut self) {
        if !self.done && self.client.batch_execute("ROLLBACK").is_err() {
            self.client.driver.connection.take();
        }
    }
}

impl Deref for DatabaseTransaction<'_> {
    type Target = DatabaseClient;

    fn deref(&self) -> &Self::Target {
        self.client
    }
}

impl DerefMut for DatabaseTransaction<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.client
    }
}
