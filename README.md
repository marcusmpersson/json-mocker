## JSON MOCKER
### A simple JSON to API mocker for testing and prototyping.

This was created to quickly create frontend MVPs before the backend is ready.
It's best used in small groups of developers where API changes happen frequently.

### Features
- Simple JSON structure for defining new endpoints.
- Supports GET, POST, PUT, DELETE methods.
- Hot reloading of paths on file changes, so no need to restart the server.

### How to run
1. Clone the repository:
   ```bash
   git clone https://github.com/marcusmpersson/json-mocker.git
    ```
   
2. Navigate to the project directory:
3. Make sure you have rust installed. If not, you can install it from [here](https://www.rust-lang.org/tools/install).
4. Run the project using cargo:
5. ```bash
   cargo run -- --addr 127.0.0.1:3000 --config example.json
   ```