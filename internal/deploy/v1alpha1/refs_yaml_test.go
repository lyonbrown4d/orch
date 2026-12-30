package v1alpha1_test

import (
	"slices"
	"testing"

	deployv1 "github.com/lyonbrown4d/orch/internal/deploy/v1alpha1"
)

func TestParseAppYAMLReferences(t *testing.T) {
	app, err := deployv1.ParseAppYAML([]byte(`
workloads:
  - name: api
    dependsOn: [cache, {name: db, condition: ready}]
    mounts:
      - volume: data
      - volume: {name: logs}
ingresses:
  - routes:
      - backend: api:http
      - backend: {workload: api, endpoint: admin}
`))
	if err != nil {
		t.Fatal(err)
	}
	if len(app.Workloads) != 1 || len(app.Ingresses) != 1 {
		t.Fatalf("unexpected app: %+v", app)
	}
	w := app.Workloads[0]
	want := []deployv1.WorkloadRef{{Name: "cache"}, {Name: "db", Condition: deployv1.DependencyConditionReady}}
	if !slices.Equal(w.DependsOn, want) {
		t.Fatalf("dependencies: %+v", w.DependsOn)
	}
	mounts := []deployv1.Mount{{Volume: deployv1.VolumeRef{Name: "data"}}, {Volume: deployv1.VolumeRef{Name: "logs"}}}
	if !slices.Equal(w.Mounts, mounts) {
		t.Fatalf("mounts: %+v", w.Mounts)
	}
	routes := app.Ingresses[0].Routes
	wantRoutes := []deployv1.IngressRoute{
		{Backend: deployv1.EndpointRef{Workload: "api", Endpoint: "http"}},
		{Backend: deployv1.EndpointRef{Workload: "api", Endpoint: "admin"}},
	}
	if !slices.Equal(routes, wantRoutes) {
		t.Fatalf("routes: %+v", routes)
	}
}
