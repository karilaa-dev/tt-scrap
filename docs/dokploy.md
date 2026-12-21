# Dokploy deployment settings

The old process must release the database schema before a replacement starts. Apply the checked-in [Swarm settings](../deploy/dokploy/swarm-settings.json) to the application in Dokploy. They target the Railpack binary. For the Dockerfile image, clear the Dokploy health check to use the image default, or use `tt-scrap healthcheck`.

Save the settings under **Advanced** (Health Check, Update Config, Rollback Config, Stop Grace Period) or with the API. Dokploy overwrites manual `docker service update` changes at the next deploy.

```sh
deploy/dokploy/swarm-settings.sh payload <applicationId> > payload.json
curl --fail -X POST "$DOKPLOY_URL/api/application.update" \
  -H "x-api-key: $DOKPLOY_API_KEY" -H 'Content-Type: application/json' --data @payload.json
```

Saving changes takes effect at the next deploy. Plan for downtime during the old task's shutdown and the replacement's startup and readiness check. An incomplete identity pool or a rollback can extend the outage.

### First deploy after saving the settings

An existing task keeps its original stop grace period. A direct first update can kill it mid-save or roll it back using the old start-first policy. On a single-node Swarm, pause scheduling while stopping the old task and scale to zero before deploying. This procedure was exercised on Docker 29.7.2. [Swarm task specification](https://github.com/moby/swarmkit/blob/master/design/task_model.md#spec)

Before the window, on the Docker host:

- `docker node ls` lists exactly one node, with availability `Active`. Pausing does not stop scheduling on other nodes.
- `docker service ls` shows every service at its desired replica count, and no other Dokploy deploy is running or queued. Turn off automatic deploys for the application until the procedure ends. A deploy that starts before step 6 stops the old task with the 10-second limit.
- The four settings are saved in Dokploy. `docker service inspect --format '{{.Spec.Mode.Replicated.Replicas}} {{if .UpdateStatus}}{{.UpdateStatus.State}}{{end}}' <appName>` prints `1`, followed by nothing, `completed` or `rollback_completed`.
- You can run SQL on the application's database (`DB_URL`).

Set `app=<appName>` and `node=$(docker node ls -q)`, then:

1. Pause scheduling: `docker node update --availability pause "$node"`. Running containers keep running. New tasks of every service on the host stay pending until step 5, so keep steps 1 to 5 short; they take about a minute and a half. If anything goes wrong before step 5, run step 5 before anything else.
2. Stop the old container with the full grace period. `ctr=$(docker ps -q -f label=com.docker.swarm.service.name="$app")` must be one container ID. Run `docker stop --time 60 "$ctr"`. `docker inspect --format '{{.State.ExitCode}}' "$ctr"` must print `0`; `137` means it was killed. `docker logs --tail 100 "$ctr"` must contain `service stopping` and must not contain `identity state not saved before shutdown`.
3. Wait until `docker service ps "$app"` shows the replacement with current state `Pending` and the error `no suitable node`. Swarm creates it about a second after the stop. Then run `docker service scale --detach "$app"=0`. Scaling before the replacement exists can leave it in the slot, and the deploy then replaces it as a rolling update.
4. Check that nothing of the service is left. `docker service ps "$app" --format '{{.DesiredState}}' | grep -vx -e Shutdown -e Remove` and `docker ps -q -f label=com.docker.swarm.service.name="$app"` must print nothing, both now and again 10 seconds later. The identity pool lock must be free. This query prints `0`; replace `public` with the value of `SCRAP_DB_SCHEMA` (formerly `DB_SCHEMA`) if set:

   ```sql
   SELECT count(*) FROM pg_locks
   WHERE locktype = 'advisory' AND granted AND objsubid = 1
     AND classid = (hashtextextended('public.scrap_app.ram_pool', 0) >> 32)::bit(32)::int::oid
     AND objid = hashtextextended('public.scrap_app.ram_pool', 0)::bit(32)::int::oid;
   ```

5. Resume scheduling: `docker node update --availability active "$node"`. Repeat the checks from step 4; nothing may start.
6. Deploy the application in Dokploy. Swarm starts one task from the new specification. The service is down from step 2 until that task is healthy, including Dokploy's build.
7. `docker ps -f label=com.docker.swarm.service.name="$app" --format '{{.Status}}'` shows `(healthy)`, `docker node ls` shows `Active`, and the settings check below passes. Turn automatic deploys back on.

If the procedure stops before step 6, run step 5 if needed, then `docker service scale "$app"=1`. Swarm starts the previous version from the unchanged old specification. Do the same if Dokploy's build fails in step 6, because the service is still at zero replicas.

A first deploy from zero adds a task without a rolling update. If the new version stays unhealthy, scale to zero and deploy the previous or a fixed commit from Dokploy. A Swarm rollback would restore zero replicas. Subsequent updates can roll back to a specification with the new settings.

After deploying, compare the live service with the settings. Run the checker where `jq` is available.

```sh
docker service inspect <appName> | deploy/dokploy/swarm-settings.sh check
```

## Log retention

Dokploy 0.30 overwrites per-service log settings on deploy. Merge the [log driver options](../deploy/dokploy/daemon.json) into `/etc/docker/daemon.json`. Schedule a host-wide maintenance window for the Docker daemon restart and check recovery of all services. The options apply when containers are created. Existing containers need recreation to pick up the log limits.
