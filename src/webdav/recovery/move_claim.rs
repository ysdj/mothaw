use super::*;

impl Remote {
    fn sibling(&self, name: &str) -> Result<Url> {
        let mut url = self.bundle.clone();
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid WebDAV URL"))?
            .pop()
            .push(name);
        Ok(url)
    }
    async fn put_claim(&self, url: &Url, data: Vec<u8>) -> Result<()> {
        let response = self
            .send(
                "PUT",
                url,
                Some(data),
                &[header("content-type", "application/json")],
                DEFAULT_RESPONSE_LIMIT,
            )
            .await?;
        let response = expect_success("PUT", url, response)?;
        ensure!(
            matches!(response.status, 200 | 201 | 204),
            "claim write failed"
        );
        Ok(())
    }
    async fn move_new(&self, from: &Url, to: &Url) -> Result<u16> {
        let response = self
            .send(
                "MOVE",
                from,
                None,
                &[header("Destination", to.as_str()), header("Overwrite", "F")],
                DEFAULT_RESPONSE_LIMIT,
            )
            .await?;
        let status = response.status;
        if !matches!(status, 201 | 204 | 404 | 409 | 412 | 423) {
            if (200..300).contains(&status) {
                anyhow::bail!("unexpected MOVE response")
            }
            return Err(http_failure("MOVE", from, response));
        }
        Ok(status)
    }
    async fn remove_claim_file(&self, url: &Url) -> Result<()> {
        let res = self
            .send("DELETE", url, None, &[], DEFAULT_RESPONSE_LIMIT)
            .await?;
        if res.status != 404 {
            let res = expect_success("DELETE", url, res)?;
            ensure!(matches!(res.status, 200 | 204), "claim cleanup failed");
        }
        Ok(())
    }
    async fn verify_move(&self) -> Result<()> {
        let token = uuid::Uuid::new_v4().simple();
        let path = |suffix: &str| {
            self.sibling(&format!(".young-router-login-probe-{token}-{suffix}.json"))
        };
        let (a, b, target) = (path("a")?, path("b")?, path("target")?);
        let first = serde_json::to_vec(&json!({"owner":"first"}))?;
        let result = async {
            self.put_claim(&a, first.clone()).await?;
            self.put_claim(&b, serde_json::to_vec(&json!({"owner":"second"}))?)
                .await?;
            ensure!(
                matches!(self.move_new(&a, &target).await?, 201 | 204),
                "MOVE unavailable"
            );
            ensure!(
                matches!(self.move_new(&b, &target).await?, 409 | 412),
                "MOVE overwrote existing target"
            );
            ensure!(
                self.read_claim(&target)
                    .await?
                    .is_some_and(|(bytes, _)| bytes == first),
                "MOVE target changed"
            );
            Ok(())
        }
        .await;
        for url in [&a, &b, &target] {
            let _ = self.remove_claim_file(url).await;
        }
        result
    }
    async fn claim_at(&self, url: &Url) -> Result<Option<Claim>> {
        let Some((raw, _)) = self.read_claim(url).await? else {
            return Ok(None);
        };
        let row: Claim = strict(&raw)?;
        ensure!(
            !row.owner.is_empty() && row.expires_at >= 0,
            "invalid claim"
        );
        row.attempt()?;
        Ok(Some(row))
    }
}
impl ConditionalLease {
    pub(super) async fn save(&self, row: &Claim, tag: Option<String>) -> Result<()> {
        let data = serde_json::to_vec(row)?;
        if self.atomic_move {
            return self.remote.put_claim(&self.url, data).await;
        }
        ensure!(
            self.remote
                .compare_write(&self.url, Some(&tag.context("missing claim ETag")?), data)
                .await?,
            "WebDAV claim changed"
        );
        Ok(())
    }
    pub(super) async fn acquire_move(self) -> Result<Option<Lease>> {
        let remote = &self.remote;
        remote.verify_move().await?;
        let mut stale = self.url.clone();
        stale.set_path(&format!("{}.stale", self.url.path()));
        let previous = if let Some(row) = remote.claim_at(&self.url).await? {
            if row.expires_at > Utc::now().timestamp() {
                return Ok(None);
            }
            remote.remove_claim_file(&stale).await?;
            if !matches!(remote.move_new(&self.url, &stale).await?, 201 | 204) {
                return Ok(None);
            }
            let moved = remote
                .claim_at(&stale)
                .await?
                .context("expired claim disappeared")?;
            if moved.owner != row.owner || moved.expires_at != row.expires_at {
                let _ = remote.move_new(&stale, &self.url).await?;
                return Ok(None);
            }
            Some(moved)
        } else {
            remote.claim_at(&stale).await?
        };
        if previous
            .as_ref()
            .is_some_and(|c| c.expires_at > Utc::now().timestamp())
        {
            return Ok(None);
        }
        let mut next = previous.unwrap_or(Claim {
            owner: String::new(),
            expires_at: 0,
            at: None,
            state: None,
            retry_at: None,
        });
        next.owner = self.owner.clone();
        next.expires_at = Utc::now().timestamp() + LEASE_SECONDS as i64;
        let source = remote.sibling(&format!(
            ".young-router-login-owner-{}.json",
            uuid::Uuid::new_v4().simple()
        ))?;
        let deadline = Instant::now() + Duration::from_secs(LEASE_SECONDS);
        let result = async {
            remote
                .put_claim(&source, serde_json::to_vec(&next)?)
                .await?;
            remote.move_new(&source, &self.url).await
        }
        .await;
        if !matches!(result, Ok(201 | 204)) {
            let _ = remote.remove_claim_file(&source).await;
            ensure!(matches!(result?, 409 | 412 | 423), "claim source lost");
            return Ok(None);
        }
        let (saved, _) = self.current().await?;
        ensure!(saved.attempt()? == next.attempt()?, "claim state changed");
        remote.remove_claim_file(&stale).await?;
        Ok(Some(Lease {
            remote: remote.clone(),
            url: self.url.clone(),
            token: None,
            deadline,
            conditional: Some(Box::new(self)),
        }))
    }
}
