package docker_test

import (
	"net/netip"
	"slices"
	"testing"

	"github.com/arcgolabs/collectionx/list"
	"github.com/moby/moby/api/types/container"
	"github.com/moby/moby/api/types/network"

	deployv1 "github.com/lyonbrown4d/orch/internal/deploy/v1alpha1"
	runtimedocker "github.com/lyonbrown4d/orch/internal/runtime/docker"
	"github.com/lyonbrown4d/orch/internal/runtime/runconfig"
)

func TestContainerLabelsMergesDockerLabels(t *testing.T) {
	labels := runtimedocker.ContainerLabels(
		deployv1.Metadata{Name: "app", Namespace: "demo"},
		deployv1.Workload{
			Name:    "api",
			Runtime: deployv1.RuntimeDocker,
			Run: deployv1.RunSpec{
				Options: deployv1.RunOptions{
					Docker: &deployv1.DockerOptions{
						Labels: map[string]string{
							"team":                    "platform",
							"custom.orch.io/workload": "ignored",
							"orch.io/app":             "ignored",
						},
					},
				},
			},
		},
	)

	if labels["team"] != "platform" {
		t.Fatalf("team label = %q", labels["team"])
	}
	if labels["orch.io/app"] != "app" {
		t.Fatalf("orch.io/app label = %q", labels["orch.io/app"])
	}
	if labels["orch.io/namespace"] != "demo" {
		t.Fatalf("orch.io/namespace label = %q", labels["orch.io/namespace"])
	}
	if labels["orch.io/workload"] != "api" {
		t.Fatalf("orch.io/workload label = %q", labels["orch.io/workload"])
	}
}

func TestWorkloadLabelsMatch(t *testing.T) {
	meta := deployv1.Metadata{Name: "app", Namespace: "demo"}
	workload := deployv1.Workload{Name: "api", Runtime: deployv1.RuntimeDocker}
	labels := runtimedocker.ContainerLabels(meta, workload)

	if !runtimedocker.WorkloadLabelsMatch(labels, meta, workload) {
		t.Fatal("expected labels to match app/workload identity")
	}
	if runtimedocker.WorkloadLabelsMatch(labels, deployv1.Metadata{Name: "other", Namespace: "demo"}, workload) {
		t.Fatal("expected app mismatch to fail")
	}
	if runtimedocker.WorkloadLabelsMatch(labels, meta, deployv1.Workload{Name: "other", Runtime: deployv1.RuntimeDocker}) {
		t.Fatal("expected workload mismatch to fail")
	}
}

type fakeWorkloadDNS struct{}

func (fakeWorkloadDNS) WorkloadNameserver() (string, bool) {
	return "172.17.0.1", true
}

func (fakeWorkloadDNS) WorkloadSearchDomains(namespace string) *list.List[string] {
	return list.NewList(namespace+".svc.orch.local", "svc.orch.local", "orch.local")
}

func TestApplyWorkloadDNS(t *testing.T) {
	hostCfg := &container.HostConfig{}
	if err := runtimedocker.ApplyWorkloadDNS(hostCfg, fakeWorkloadDNS{}, "demo"); err != nil {
		t.Fatal(err)
	}

	if len(hostCfg.DNS) != 1 || hostCfg.DNS[0].String() != "172.17.0.1" {
		t.Fatalf("DNS = %#v", hostCfg.DNS)
	}
	wantSearch := []string{"demo.svc.orch.local", "svc.orch.local", "orch.local"}
	if len(hostCfg.DNSSearch) != len(wantSearch) {
		t.Fatalf("DNSSearch = %#v", hostCfg.DNSSearch)
	}
	for i := range wantSearch {
		if hostCfg.DNSSearch[i] != wantSearch[i] {
			t.Fatalf("DNSSearch = %#v", hostCfg.DNSSearch)
		}
	}
}

func TestApplyLocalMounts(t *testing.T) {
	hostCfg := &container.HostConfig{}
	runtimedocker.ApplyLocalMounts(hostCfg, list.NewList(runconfig.Mount{
		VolumeName: "orch-demo-app-data",
		Target:     "/var/lib/app",
		ReadOnly:   true,
	}))

	if len(hostCfg.Mounts) != 1 {
		t.Fatalf("mounts = %#v", hostCfg.Mounts)
	}
	got := hostCfg.Mounts[0]
	if string(got.Type) != "volume" || got.Source != "orch-demo-app-data" || got.Target != "/var/lib/app" || !got.ReadOnly {
		t.Fatalf("mount = %#v", got)
	}
}

func TestApplyEndpointPorts(t *testing.T) {
	workload := deployv1.Workload{
		Endpoints: []deployv1.Endpoint{
			{Name: "http", Port: 80, Protocol: deployv1.ProtoHTTP, HostPort: 8080, HostIP: "127.0.0.1"},
			{Name: "dns", Port: 53, Protocol: deployv1.ProtoUDP, HostPort: 5353},
			{Name: "internal", Port: 9090, Protocol: deployv1.ProtoTCP},
		},
	}
	ctrCfg := &container.Config{}
	hostCfg := &container.HostConfig{}

	if err := runtimedocker.ApplyEndpointPorts(ctrCfg, hostCfg, workload); err != nil {
		t.Fatal(err)
	}
	for _, port := range []string{"80/tcp", "53/udp", "9090/tcp"} {
		if _, ok := ctrCfg.ExposedPorts[network.MustParsePort(port)]; !ok {
			t.Fatalf("missing %s in ExposedPorts = %#v", port, ctrCfg.ExposedPorts)
		}
	}
	http := []network.PortBinding{{HostIP: netip.MustParseAddr("127.0.0.1"), HostPort: "8080"}}
	if got := hostCfg.PortBindings[network.MustParsePort("80/tcp")]; !slices.Equal(got, http) {
		t.Fatalf("80/tcp bindings = %#v", got)
	}
	if got := hostCfg.PortBindings[network.MustParsePort("53/udp")]; !slices.Equal(got, []network.PortBinding{{HostPort: "5353"}}) {
		t.Fatalf("53/udp bindings = %#v", got)
	}
	if _, ok := hostCfg.PortBindings[network.MustParsePort("9090/tcp")]; ok {
		t.Fatalf("unexpected internal binding: %#v", hostCfg.PortBindings)
	}
}

func TestApplyEndpointPortsRejectsInvalidHostIP(t *testing.T) {
	workload := deployv1.Workload{Endpoints: []deployv1.Endpoint{{Port: 80, HostPort: 8080, HostIP: "bad-ip"}}}
	host := &container.HostConfig{}
	if err := runtimedocker.ApplyEndpointPorts(&container.Config{}, host, workload); err == nil || len(host.PortBindings) != 0 {
		t.Fatalf("invalid host IP should fail without publishing, got %v, %v", err, host.PortBindings)
	}
}
