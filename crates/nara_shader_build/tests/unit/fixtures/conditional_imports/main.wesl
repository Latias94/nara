@if(ENABLED) import package::middle::value;

@compute @workgroup_size(1) fn run() {
    @if(ENABLED) let x = value();
}
