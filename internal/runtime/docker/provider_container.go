package docker

import (
	"context"
	"fmt"
	"net/netip"
	"strconv"
	"strings"
	"time"

	"github.com/arcgolabs/collectionx/list"
	"github.com/cenkalti/backoff/v7"
	cerrdefs "github.com/containerd/errdefs"
	"github.com/moby/moby/api/types/container"
	dockermount "github.com/moby/moby/api/types/mount"
	"github.com/moby/moby/api/types/network"
	"github.com/moby/moby/client"

	deployv1 "github.com/lyonbrown4d/orch/internal/deploy/v1alpha1"
	"github.com/lyonbrown4d/orch/internal/runtime/runconfig"
	"github.com/lyonbrown4d/orch/internal/workloadmeta"
	"github.com/lyonbrown4d/orch/pkg/oopsx"
)

func (p *Provider) deployWorkloadContainer(ctx context.Context, cli *client.Client, meta deployv1.Metadata, w deployv1.Workload, ref string) error {
	name := workloadmeta.OrchContainerName(meta, w.Name)
	ctrCfg := dockerContainerConfig(meta, w, ref)
	hostCfg, err := p.dockerHostConfig(meta, w)
	if err != nil {
		return err
	}
	if portErr := ApplyEndpointPorts(ctrCfg, hostCfg, w); portErr != nil {
		return portErr
	}

	_, err = backoff.Retry(ctx, func() (struct{}, error) {
		return p.deployWorkloadContainerOnce(ctx, cli, meta, w, name, ctrCfg, hostCfg)
	}, backoff.WithBackOff(backoff.NewConstantBackOff(200*time.Millisecond)), backoff.WithMaxTries(10))
	if err != nil {
		return oopsx.B("runtime", "docker").Wrapf(err, "docker deploy workload %q", w.Name)
	}
	return nil
}

func dockerContainerConfig(meta deployv1.Metadata, w deployv1.Workload, ref string) *container.Config {
	return &container.Config{
		Image:      ref,
		Entrypoint: w.Run.Exec.Command,
		Cmd:        w.Run.Exec.Args,
		Env:        runconfig.Env(w.EnvList()).Values(),
		WorkingDir: strings.TrimSpace(w.Run.Cwd),
		Labels:     ContainerLabels(meta, w),
	}
}

func (p *Provider) dockerHostConfig(meta deployv1.Metadata, w deployv1.Workload) (*container.HostConfig, error) {
	hostCfg := &container.HostConfig{}
	applyDockerResources(hostCfg, w)
	applyDockerOptions(hostCfg, w)
	if err := ApplyWorkloadDNS(hostCfg, p.dns, meta.Namespace); err != nil {
		return nil, err
	}
	localMounts, err := runconfig.LocalMounts("", meta, w)
	if err != nil {
		return nil, oopsx.B("runtime", "docker").Wrapf(err, "resolve local mounts")
	}
	ApplyLocalMounts(hostCfg, localMounts)
	return hostCfg, nil
}

// ApplyEndpointPorts exposes all endpoints and publishes those with a host port.
func ApplyEndpointPorts(cfg *container.Config, hostCfg *container.HostConfig, w deployv1.Workload) error {
	if cfg.ExposedPorts == nil && len(w.Endpoints) != 0 {
		cfg.ExposedPorts = make(network.PortSet, len(w.Endpoints))
	}
	for _, endpoint := range w.Endpoints {
		port, err := dockerEndpointPort(endpoint)
		if err != nil {
			return err
		}
		cfg.ExposedPorts[port] = struct{}{}
		if endpoint.HostPort <= 0 {
			continue
		}
		if bindErr := bindEndpointPort(hostCfg, port, endpoint); bindErr != nil {
			return bindErr
		}
	}
	return nil
}

func dockerEndpointPort(endpoint deployv1.Endpoint) (network.Port, error) {
	proto := "tcp"
	if endpoint.Protocol == deployv1.ProtoUDP {
		proto = "udp"
	}
	port, err := network.ParsePort(strconv.Itoa(endpoint.Port) + "/" + proto)
	if err != nil {
		return network.Port{}, oopsx.B("runtime", "docker").Wrapf(err, "parse endpoint %q port", endpoint.Name)
	}
	return port, nil
}

func bindEndpointPort(hostCfg *container.HostConfig, port network.Port, endpoint deployv1.Endpoint) error {
	binding := network.PortBinding{HostPort: strconv.Itoa(endpoint.HostPort)}
	if ip := strings.TrimSpace(endpoint.HostIP); ip != "" {
		addr, err := netip.ParseAddr(ip)
		if err != nil {
			return oopsx.B("runtime", "docker").Wrapf(err, "parse endpoint %q host IP", endpoint.Name)
		}
		binding.HostIP = addr
	}
	if hostCfg.PortBindings == nil {
		hostCfg.PortBindings = network.PortMap{}
	}
	hostCfg.PortBindings[port] = append(hostCfg.PortBindings[port], binding)
	return nil
}

func applyDockerResources(hostCfg *container.HostConfig, w deployv1.Workload) {
	if w.Resources == nil {
		return
	}
	hostCfg.Memory = w.Resources.MemoryBytes
	hostCfg.NanoCPUs = runconfig.NanoCPUs(w.Resources.CPUMillis)
}

func applyDockerOptions(hostCfg *container.HostConfig, w deployv1.Workload) {
	if w.Run.Options.Docker == nil {
		return
	}
	if mode := strings.TrimSpace(w.Run.Options.Docker.NetworkMode); mode != "" {
		hostCfg.NetworkMode = container.NetworkMode(mode)
	}
	hostCfg.Privileged = w.Run.Options.Docker.Privileged
}

func (p *Provider) deployWorkloadContainerOnce(
	ctx context.Context,
	cli *client.Client,
	meta deployv1.Metadata,
	w deployv1.Workload,
	name string,
	ctrCfg *container.Config,
	hostCfg *container.HostConfig,
) (struct{}, error) {
	containerID, createErr := p.createDockerContainer(ctx, cli, meta, w, name, ctrCfg, hostCfg)
	if createErr != nil {
		return struct{}{}, permanentDockerDeployError(createErr)
	}
	if containerID == "" {
		return struct{}{}, nil
	}
	if err := p.dockerRunAfterCreate(ctx, cli, meta, w, name, containerID); err != nil {
		if isDockerMarkedForRemoval(err) {
			return struct{}{}, err
		}
		return struct{}{}, permanentDockerDeployError(err)
	}
	return struct{}{}, nil
}

func permanentDockerDeployError(err error) error {
	return fmt.Errorf("permanent docker deploy error: %w", backoff.Permanent(err))
}

// ApplyLocalMounts injects local runtime volumes into Docker-compatible host config.
func ApplyLocalMounts(hostCfg *container.HostConfig, mounts *list.List[runconfig.Mount]) {
	if hostCfg == nil || mounts == nil {
		return
	}
	mounts.Range(func(_ int, m runconfig.Mount) bool {
		hostCfg.Mounts = append(hostCfg.Mounts, dockermount.Mount{
			Type:     dockermount.TypeVolume,
			Source:   m.VolumeName,
			Target:   m.Target,
			ReadOnly: m.ReadOnly,
		})
		return true
	})
}

func (p *Provider) createDockerContainer(
	ctx context.Context,
	cli *client.Client,
	meta deployv1.Metadata,
	w deployv1.Workload,
	name string,
	ctrCfg *container.Config,
	hostCfg *container.HostConfig,
) (string, error) {
	createResp, err := cli.ContainerCreate(ctx, client.ContainerCreateOptions{Config: ctrCfg, HostConfig: hostCfg, Name: name})
	if err == nil {
		return createResp.ID, nil
	}
	if !cerrdefs.IsConflict(err) {
		return "", oopsx.B("runtime", "docker").Wrapf(err, "docker create %q", name)
	}
	return p.createDockerContainerAfterConflict(ctx, cli, meta, w, name, ctrCfg, hostCfg)
}

func (p *Provider) createDockerContainerAfterConflict(
	ctx context.Context,
	cli *client.Client,
	meta deployv1.Metadata,
	w deployv1.Workload,
	name string,
	ctrCfg *container.Config,
	hostCfg *container.HostConfig,
) (string, error) {
	containerID, err := backoff.Retry(ctx, func() (string, error) {
		ready, err := p.prepareExistingDockerContainer(ctx, cli, meta, w, name)
		if err != nil {
			return "", backoff.Permanent(err)
		}
		if ready {
			return "", nil
		}
		createResp, err := cli.ContainerCreate(ctx, client.ContainerCreateOptions{Config: ctrCfg, HostConfig: hostCfg, Name: name})
		if err == nil {
			return createResp.ID, nil
		}
		if cerrdefs.IsConflict(err) {
			return "", oopsx.B("runtime", "docker").Wrapf(err, "docker create conflict %q", name)
		}
		return "", backoff.Permanent(oopsx.B("runtime", "docker").Wrapf(err, "docker create %q", name))
	}, backoff.WithBackOff(backoff.NewConstantBackOff(200*time.Millisecond)), backoff.WithMaxTries(10))
	if err != nil {
		return "", oopsx.B("runtime", "docker").Wrapf(err, "docker create %q", name)
	}
	return containerID, nil
}

func isDockerMarkedForRemoval(err error) bool {
	return err != nil && strings.Contains(strings.ToLower(err.Error()), "marked for removal")
}

func (p *Provider) dockerRunAfterCreate(ctx context.Context, cli *client.Client, meta deployv1.Metadata, w deployv1.Workload, name, containerID string) error {
	removeFailed := func(stage string, cleanupErr error) {
		if _, rmErr := cli.ContainerRemove(ctx, containerID, client.ContainerRemoveOptions{Force: true}); rmErr != nil {
			p.logger.Warn("docker: remove container after failure", "stage", stage, "remove_error", rmErr, "cause", cleanupErr)
		}
	}

	if _, startErr := cli.ContainerStart(ctx, containerID, client.ContainerStartOptions{}); startErr != nil {
		removeFailed("start", startErr)
		return oopsx.B("runtime", "docker").Wrapf(startErr, "docker start %q", containerID)
	}

	inspect, err := cli.ContainerInspect(ctx, containerID, client.ContainerInspectOptions{})
	if err != nil {
		removeFailed("inspect", err)
		return oopsx.B("runtime", "docker").Wrapf(err, "docker inspect after start")
	}
	if err := p.recordDockerWorkloadDNS(ctx, meta, w, name, inspect.Container); err != nil {
		removeFailed("record_dns", err)
		return err
	}

	p.logger.Info("docker workload running", "container", name, "workload", w.Name)
	return nil
}
